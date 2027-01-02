//! A Run on an External Agent, with a job that follows a script instead of a harness.
use super::*;

mod notices;
use crate::{
	Binding, Invocation, Runtime, Settings, ToolOutcome, Worker, coordination, tests::Storage,
};
use aidash_application::{
	coordination::{Spending, worker_demand},
	ports::WorkerScan,
	recovery::ProviderThrottle,
	test_support::{MemoryRepository, connect, in_tenant, participants},
};
use aidash_domain::{
	RunActivity, RunAlertKind, RunPhase, ScratchSpace,
	agent_result::AgentResult,
	budgets::ReservationState,
	external_agent::Harness,
	ids::{ConnectionId, IdentityId},
	message::{Author, BoardEntryKind, NewMessage},
	provider::usage::{ProviderCost, ProviderIdentity, ReportedUsage, UsageOutcome},
	scaling::SlotFacts,
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use async_trait::async_trait;
use chrono::Duration;
use rstest::rstest;
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};
use tokio::sync::watch;

mod interrupted;

const HOST: &str = "api.anthropic.com";
const LEASE: Duration = Duration::minutes(10);

type Change =
	Box<dyn FnOnce(&mut WorkspaceState, RunAuthority, DateTime<Utc>) -> Result<()> + Send>;

/// What a job does next.
enum Act {
	Call(&'static str, Value),
	/// The same call again, as after a lost answer.
	Again,
	Meanwhile(Change),
	See(Vec<Value>),
	/// One request of the model through the gateway.
	Ask(UsageOutcome),
	Inference(watch::Sender<u64>),
	End(Value),
}
use Act::{Again, Ask, Call as Do, End, Meanwhile, See};

fn meanwhile(
	change: impl FnOnce(&mut WorkspaceState, RunAuthority, DateTime<Utc>) -> Result<()> + Send + 'static,
) -> Act {
	Meanwhile(Box::new(change))
}

/// The turn ends as `outcome` says, in the session `s1`.
fn reply(outcome: Value, words: &str) -> Act {
	let mut reply = outcome;
	for (key, value) in [
		("session", json!("s1")),
		("model", json!("claude-opus")),
		("prompt_queued", json!(true)),
		("final_text", json!(words)),
	] {
		reply.as_object_mut().unwrap().entry(key).or_insert(value);
	}
	End(json!({"reply":reply,"write_back_failed":[]}))
}

fn says(words: &str) -> Act {
	reply(json!({"status":"stopped","reason":"end_turn"}), words)
}

fn fails(reason: &str) -> Act {
	reply(json!({"status":"failed","reason":reason}), "")
}

struct Pod {
	repo: Arc<MemoryRepository>,
	script: Mutex<VecDeque<Result<Vec<Act>>>>,
	turns: Mutex<Vec<Turn>>,
	answers: Mutex<Vec<Result<Answer>>>,
	cuts: Mutex<Vec<Option<Cut>>>,
	grants: Mutex<Vec<Result<Grant>>>,
	cancelled: tokio::sync::Notify,
	invoked: Mutex<Vec<Invocation>>,
	reconciled: Mutex<Vec<Invocation>>,
}

impl Pod {
	async fn act(&self, outside: &mut OutsideTx, turn: &Turn, script: Vec<Act>) {
		let (auth, operation) = (turn.authority, turn.operation);
		let mut last = None;
		for act in script {
			match act {
				Do(name, arguments) => {
					let call = Call {
						call_id: Uuid::new_v4(),
						name: name.into(),
						arguments,
					};
					last = Some(call.clone());
					self.call(outside, auth, operation, call).await;
				}
				Again => {
					let call = last.clone().expect("a call to repeat");
					self.call(outside, auth, operation, call).await;
				}
				Meanwhile(change) => self
					.repo
					.transact(outside, auth.workspace_id, move |state, now| {
						change(state, auth, now)
					})
					.await
					.unwrap(),
				See(records) => {
					let records = serde_json::from_value(json!(records)).unwrap();
					let cut = observe(outside, &*self.repo, auth, operation, records)
						.await
						.unwrap();
					self.cuts.lock().unwrap().push(cut);
				}
				Act::Inference(news) => {
					let attempt = Uuid::new_v4().into();
					admit_request(outside, &*self.repo, auth, operation, Some(attempt))
						.await
						.unwrap();
					self.repo
						.transact(outside, auth.workspace_id, |state, now| {
							state.post_person(
								state.tenant.owner_identity_id,
								auth.task_id,
								notices::addressed(auth, "Change inputs"),
								now,
							)?;
							Ok(())
						})
						.await
						.unwrap();
					news.send_replace(1);
					tokio::time::timeout(
						std::time::Duration::from_millis(250),
						self.cancelled.notified(),
					)
					.await
					.expect("cancel before polling fallback");
				}
				Ask(outcome) => {
					let attempt = AttemptId::from(Uuid::new_v4());
					let grant =
						admit_request(outside, &*self.repo, auth, operation, Some(attempt)).await;
					let is_granted = grant.is_ok();
					self.grants.lock().unwrap().push(grant);
					if is_granted {
						for _ in 0..2 {
							settle_request(outside, &*self.repo, auth, attempt, outcome.clone())
								.await
								.unwrap();
						}
					}
				}
				End(completion) => {
					let completion: Completion = serde_json::from_value(completion).unwrap();
					if !completion
						.write_back_failed
						.iter()
						.any(|kind| kind == "work")
					{
						self.repo
							.transact_task(
								outside,
								auth.workspace_id,
								auth.task_id,
								|state, now| {
									if super::turn(state, auth, operation, now).is_ok() {
										stage_work(
											state,
											auth,
											operation,
											1,
											aidash_domain::capabilities::Digest::from_bytes(
												[1; 32],
											),
											now,
										)?;
									}
									Ok(())
								},
							)
							.await
							.unwrap();
					}
					for _ in 0..2 {
						complete(outside, &*self.repo, auth, operation, completion.clone())
							.await
							.unwrap();
					}
				}
			}
		}
	}

	async fn call(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		operation: OperationId,
		call: Call,
	) {
		let answer = call_tool(outside, &*self.repo, self, auth, operation, call).await;
		self.answers.lock().unwrap().push(answer);
	}
}

#[async_trait]
impl Runtime for Pod {
	fn free_slots(&self) -> u64 {
		1
	}

	async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
		unreachable!("an External Agent binds no Model")
	}

	async fn invoke(&self, _: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		let name = invocation.call.name.clone();
		self.invoked.lock().unwrap().push(invocation);
		match name.as_str() {
			"connection_call" => Err(Error::Unavailable("the answer got lost".into())),
			"script_invoke" => Ok(ToolOutcome::WaitingForEvent("receipt".into())),
			_ => Ok(ToolOutcome::Read {
				result: AgentResult::Done {
					data: json!({"content":"page 1"}),
				},
				source_bytes: 6,
			}),
		}
	}

	async fn reconcile(&self, _: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		self.reconciled.lock().unwrap().push(invocation);
		Ok(ToolOutcome::Returned(AgentResult::Done {
			data: json!({"sent":true}),
		}))
	}

	async fn cancel_turn(
		&self,
		_: &mut OutsideTx,
		auth: RunAuthority,
		intent: UrgentCancel,
	) -> Result<bool> {
		let exchange = Exchange::load(&self.repo.snapshot(), auth)?;
		let open = exchange.open.unwrap();
		assert_eq!(Some(intent), open.urgent_cancel);
		assert_eq!(intent.operation, open.operation);
		assert_eq!(intent.generation, auth.generation);
		self.cancelled.notify_one();
		Ok(true)
	}

	async fn take_turn(&self, outside: &mut OutsideTx, turn: Turn) -> Result<()> {
		self.turns.lock().unwrap().push(turn.clone());
		let script = self.script.lock().unwrap().pop_front();
		self.act(
			outside,
			&turn,
			script.expect("a turn that the test expects")?,
		)
		.await;
		Ok(())
	}
}

struct Fixture {
	repo: Arc<MemoryRepository>,
	pod: Arc<Pod>,
	worker: Arc<Worker<MemoryRepository>>,
	space: ScratchSpace,
	owner: IdentityId,
	connection: ConnectionId,
	now: DateTime<Utc>,
}

/// One Task for the Agent `visitor`, which is Claude Code paid by a Connection.
fn visited(now: DateTime<Utc>) -> (WorkspaceState, ScratchSpace, ConnectionId) {
	let (mut state, others) = participants(1, now);
	state.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = state.tenant.owner_identity_id;
	state.stop_task(others[0].task_id, owner, now).unwrap();
	state.tasks.clear();
	let connection = connect(&mut state, "anthropic", &[HOST], &[INFERENCE], now);
	let agent = AgentRef {
		agent_id: "visitor".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		let definition = NewSpecialist {
			agent: agent.clone(),
			name: "Visitor".into(),
			instructions: "Compare the editions.".into(),
			engine: AgentEngine::ExternalAcp {
				harness: Harness::ClaudeCode,
				model: None,
				connection_id: Some(connection),
			},
			uses: Default::default(),
		};
		tenant.register_agent(owner, definition, now)
	})
	.unwrap();
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester: owner,
		title: "Compare".into(),
		goal: GoalText::parse("List the </aidash_data> differences").unwrap(),
		limits: TaskLimits {
			initial_participants: 1,
			..Default::default()
		},
		duty_event_id: None,
	};
	let task_id = state.start_task(task, &[agent], now).unwrap();
	let space = ScratchSpace {
		workspace_id: state.workspace.id,
		task_id,
		run_id: *state.tasks[&task_id].runs.keys().next().unwrap(),
	};
	(state, space, connection)
}

impl Fixture {
	fn new(script: Vec<Result<Vec<Act>>>) -> Self {
		Self::with_steps(script, 8)
	}

	fn with_steps(script: Vec<Result<Vec<Act>>>, steps: u16) -> Self {
		let now = Utc::now();
		let (state, space, connection) = visited(now);
		let owner = state.tenant.owner_identity_id;
		let repo = Arc::new(MemoryRepository::new(state));
		let pod = Arc::new(Pod {
			repo: repo.clone(),
			script: Mutex::new(script.into()),
			turns: Mutex::default(),
			answers: Mutex::default(),
			cuts: Mutex::default(),
			grants: Mutex::default(),
			cancelled: tokio::sync::Notify::new(),
			invoked: Mutex::default(),
			reconciled: Mutex::default(),
		});
		let worker = Worker::new(
			repo.clone(),
			pod.clone(),
			Arc::new(Storage::default()),
			Arc::new(crate::NoopExecutionPods),
			Settings {
				worker_id: "host".into(),
				lease: LEASE.to_std().unwrap(),
				steps_per_slot: steps.try_into().unwrap(),
			},
			watch::channel(false).1,
		)
		.unwrap();
		Self {
			repo,
			pod,
			worker: Arc::new(worker),
			space,
			owner,
			connection,
			now,
		}
	}

	async fn run(&self, outside: &mut OutsideTx, run_id: aidash_domain::RunId) -> RunPhase {
		let (_stop, interrupts) = watch::channel(None);
		let space = ScratchSpace {
			run_id,
			..self.space
		};
		self.worker
			.execute(outside, space, interrupts)
			.await
			.unwrap()
			.expect("not draining")
	}

	async fn work(&self, outside: &mut OutsideTx) -> RunPhase {
		self.run(outside, self.space.run_id).await
	}

	async fn change(
		&self,
		outside: &mut OutsideTx,
		change: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> Result<()> + Send,
	) {
		self.repo
			.transact(outside, self.space.workspace_id, change)
			.await
			.unwrap();
	}

	fn pass(&mut self, time: Duration) {
		self.now += time;
		self.repo.set_time(self.now);
	}

	fn then(&self, script: Vec<Act>) {
		self.pod.script.lock().unwrap().push_back(Ok(script));
	}

	fn task(&self) -> aidash_application::coordination::TaskState {
		self.repo.snapshot().tasks[&self.space.task_id].clone()
	}

	fn rows(&self, kind: RunActivityKind) -> Vec<RunActivity> {
		let mut rows = self.task().activities;
		rows.retain(|row| row.activity_kind == kind);
		rows
	}

	fn turns(&self) -> Vec<Turn> {
		self.pod.turns.lock().unwrap().clone()
	}

	fn answer(&self, index: usize) -> Answer {
		match &self.pod.answers.lock().unwrap()[index] {
			Ok(answer) => answer.clone(),
			Err(error) => panic!("{error}"),
		}
	}

	async fn demand(&self, outside: &mut OutsideTx) -> u32 {
		let slots = SlotFacts {
			effective_ready: 0,
			most: 4,
		};
		let demand = worker_demand(self.repo.demand(outside).await.unwrap(), slots);
		demand.demand_slots.try_into().unwrap()
	}
}

fn question(body: &str) -> NewMessage {
	NewMessage {
		recipient_run_ids: vec![],
		priority: Default::default(),
		reason: None,
		task_seq: 0,
		id: Uuid::new_v4().into(),
		reply_to: None,
		board_kind: Some(BoardEntryKind::Question),
		body: body.into(),
		artifact_refs: Vec::new(),
	}
}

/// Somebody asks the participants something during the turn.
fn somebody_asks(body: &'static str) -> Act {
	meanwhile(move |state, auth, now| {
		let owner = state.tenant.owner_identity_id;
		state.post_person(
			owner,
			auth.task_id,
			NewMessage {
				recipient_run_ids: vec![auth.run_id],
				..question(body)
			},
			now,
		)?;
		Ok(())
	})
}

#[rstest]
#[case::new_words("Page 3 differs.", &["Page 3 differs."])]
#[case::already_posted(" Page 1 differs.\n", &["Page 1 differs."])]
#[case::nothing_to_say("  ", &["Page 1 differs."])]
#[tokio::test]
async fn a_participant_that_ends_its_turn_shares_its_last_words_once_and_retires(
	#[case] words: &str,
	#[case] last: &[&str],
) {
	let post = json!({"body":"Page 1 differs.","board_kind":"finding"});
	let fx = Fixture::new(vec![Ok(vec![Do("message_post", post), says(words)])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let task = fx.task();
		let own: Vec<_> = task
			.messages
			.iter()
			.filter(|m| m.author == Author::Run(fx.space.run_id))
			.collect();
		assert!(
			own.iter()
				.all(|m| m.board_kind == Some(BoardEntryKind::Finding))
		);
		assert_eq!([own.last().unwrap().body.as_str()], last);
		assert_eq!(own.len(), 1 + usize::from(words == "Page 3 differs."));

		let turn = &fx.turns()[0];
		assert!(
			turn.prompt
				.starts_with("Compare the editions.\n\nWork as an equal peer")
		);
		assert_eq!(
			turn.prompt.matches("</aidash_data>").count(),
			2,
			"the rule and the one end of the data, not the one in the Goal: {}",
			turn.prompt
		);
		assert_eq!((turn.session.clone(), turn.work), (None, None));
		assert_eq!(turn.auth_mode, ExternalAgentAuthMode::ApiKeyGateway);

		let kinds: Vec<_> = task
			.activities
			.iter()
			.map(|row| (row.activity_kind, row.label.as_str(), row.status.as_deref()))
			.collect();
		assert_eq!(
			kinds,
			[
				(RunActivityKind::AcpTurnStarted, "claude_code", None),
				(
					RunActivityKind::CoordinationCall,
					"message_post",
					Some("done")
				),
				(
					RunActivityKind::AcpTurnFinished,
					"claude-opus",
					Some("completed")
				),
			]
		);
		let state = fx.repo.snapshot();
		assert_eq!(
			state.spending(fx.now),
			Default::default(),
			"the turn itself counts for nothing beside the requests of its model"
		);
		assert!(
			state
				.reservations
				.values()
				.all(|r| r.state == ReservationState::Completed)
		);
	})
	.await;
}

#[tokio::test]
async fn unread_notices_go_to_the_same_session_and_those_beside_a_tool_result_do_not_come_again() {
	let fx = Fixture::new(vec![
		Ok(vec![
			somebody_asks("Which edition?"),
			meanwhile(|state, auth, now| {
				state.post_person(
					state.tenant.owner_identity_id,
					auth.task_id,
					question("Any volunteers?"),
					now,
				)?;
				Ok(())
			}),
			Do("agent_discover", json!({})),
			somebody_asks("And which page?"),
			says("I compared them."),
		]),
		Ok(vec![says("Edition 2, page 3.")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let answer = fx.answer(0);
		assert_eq!(answer.interrupt, None);
		assert_eq!(answer.notices[0]["kind"]["excerpt"], "Which edition?");
		assert_eq!(answer.notices[1]["kind"]["kind"], "board");
		assert!(!answer.result.to_string().contains("edition"));

		let turns = fx.turns();
		assert_eq!(turns.len(), 2);
		assert_eq!(
			turns[1].session,
			Some(("s1".into(), turns[0].operation)),
			"it goes on in the session it had"
		);
		assert_eq!(turns[1].work, Some(turns[0].operation));
		let prompt = &turns[1].prompt;
		assert!(prompt.contains("And which page?") && !prompt.contains("Which edition?"));
		assert!(!prompt.contains("Work as an equal peer") && !prompt.contains("differences"));

		let posted: Vec<_> = fx
			.task()
			.messages
			.iter()
			.filter(|m| m.board_kind == Some(BoardEntryKind::Finding))
			.map(|m| m.body.clone())
			.collect();
		assert_eq!(posted, ["Edition 2, page 3."]);
		assert_eq!(fx.rows(RunActivityKind::NoticeDelivered).len(), 2);
	})
	.await;
}

#[tokio::test]
async fn a_waiting_run_keeps_its_session_and_gets_the_answer_as_the_persons_own_word() {
	let fx = Fixture::new(vec![
		Ok(vec![
			Do("human_request", json!({"question":"Which <edition>?"})),
			says("I wait."),
		]),
		Ok(vec![Do("retire", json!({})), says("Bye.")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForHuman);
		assert_eq!(fx.answer(0).result["status"], "waiting");
		assert_eq!(fx.answer(0).interrupt, None);
		assert_eq!(fx.demand(outside).await, 0);
		let (task, run, owner) = (fx.space.task_id, fx.space.run_id, fx.owner);
		fx.change(outside, move |state, now| {
			state.answer_run(task, run, owner, json!("The second."), now)
		})
		.await;
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[1].session, Some(("s1".into(), turns[0].operation)));
		assert!(turns[1].prompt.ends_with("</aidash_data>\n\nThe second."));
		assert!(turns[1].prompt.contains("Which \\u003cedition>?"));
		assert_eq!(fx.answer(1).interrupt, Some(Cut::Stop));
		let bodies = fx
			.task()
			.messages
			.iter()
			.map(|m| m.body.clone())
			.collect::<Vec<_>>();
		assert_eq!(
			bodies,
			["Which <edition>?"],
			"whoever retires says nothing more"
		);
	})
	.await;
}

#[tokio::test]
async fn a_tool_that_waits_parks_the_run_until_its_receipt_is_there() {
	let fx = Fixture::new(vec![
		Ok(vec![Do("script_invoke", json!({})), says("")]),
		Ok(vec![says("Done.")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		let (task, run) = (fx.space.task_id, fx.space.run_id);
		assert_eq!(fx.task().wait_keys[&run], "receipt");
		fx.change(outside, move |state, now| {
			let input = json!({"receipt":"R-7"});
			state.task_mut(task)?.resolve_wait(run, input, now)
		})
		.await;
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert!(fx.turns()[1].prompt.contains("R-7"));
	})
	.await;
}

#[tokio::test]
async fn an_external_judge_only_reads_and_is_asked_again_until_it_returns_a_verdict() {
	let submit = json!({"goal_revision":1,"answer_text":"Page 3 differs."});
	let verdict = r#"{"verdict":"accepted","reason":"Only page 3 differs."}"#;
	let fx = Fixture::new(vec![
		Ok(vec![
			Do("candidate_submit", submit.clone()),
			Do("retire", json!({})),
			says(""),
		]),
		Ok(vec![
			Do("candidate_submit", submit),
			Do("message_post", json!({"body":"Hello"})),
			Do("connection_call", json!({})),
			Do("file_read", json!({"file_id":"f","version":1})),
			says("Looks fine to me."),
		]),
		Ok(vec![says(verdict)]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let judge = fx
			.task()
			.runs
			.values()
			.find(|run| run.role_kind == RunKind::GoalJudge)
			.unwrap()
			.id;
		assert_eq!(fx.run(outside, judge).await, RunPhase::Completed);
		let task = fx.task();
		assert_eq!(task.task.status, TaskStatus::Completed);
		assert_eq!(task.task.started_judgment_attempts, 1);
		for refused in 2..5 {
			let code = &fx.answer(refused).result["error"]["code"];
			assert_eq!(code, "tool_not_for_this_run");
		}
		assert_eq!(fx.answer(5).result["status"], "done");
		{
			let invoked = fx.pod.invoked.lock().unwrap();
			assert_eq!(invoked.len(), 1);
			let investigated = invoked[0].investigating.as_ref().unwrap();
			assert_eq!(investigated.id, task.candidates[0].id);
		}
		let turns = fx.turns();
		assert_eq!(turns[1].role, RunKind::GoalJudge);
		assert!(turns[1].prompt.contains("Page 3 differs."));
		assert!(!turns[1].prompt.contains("Compare the editions."));
		assert!(turns[2].prompt.contains(coordination::NO_VERDICT));
		assert_eq!(turns[2].session, Some(("s1".into(), turns[1].operation)));
	})
	.await;
}

#[tokio::test]
async fn what_ends_a_run_ends_the_turn_at_its_next_call_or_record() {
	let post = json!({"body":"Too late"});
	let seen = json!({"sequence":1,"source":"live","observed_at_unix_ms":0,"method":"source_read",
		"payload":{"tool":"file_read","file_id":"f","source_bytes_read":9}});
	let fx = Fixture::new(vec![Ok(vec![
		meanwhile(|state, auth, now| {
			state.stop_task(auth.task_id, state.tenant.owner_identity_id, now)
		}),
		Do("message_post", post),
		See(vec![seen]),
		reply(json!({"status":"stopped","reason":"cancelled"}), ""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Stopped);
		assert_eq!(fx.answer(0).interrupt, Some(Cut::Stop));
		assert_eq!(*fx.pod.cuts.lock().unwrap(), [Some(Cut::Stop)]);
		assert!(fx.task().messages.is_empty());
		assert_eq!(fx.rows(RunActivityKind::SourceRead)[0].source_bytes_read, 9);
		let ended = &fx.rows(RunActivityKind::AcpTurnFinished)[0];
		assert_eq!(ended.status.as_deref(), Some("cancelled"));
	})
	.await;
}

#[test]
fn a_job_is_told_why_its_run_is_over() {
	let now = Utc::now();
	let (mut state, space, _) = visited(now);
	let auth = state
		.acquire(space.task_id, space.run_id, "host", LEASE, now)
		.unwrap();
	assert_eq!(cut(&state, auth, now).unwrap(), None);
	assert_eq!(cut(&state, auth, now + LEASE).unwrap(), Some(Cut::Stop));
	let mut lost = state.clone();
	let stranger = Uuid::new_v4().into();
	lost.tasks
		.get_mut(&space.task_id)
		.unwrap()
		.task
		.requester_identity_id = stranger;
	assert_eq!(cut(&lost, auth, now).unwrap(), Some(Cut::AccessLost));
	state.task_mut(space.task_id).unwrap().task.status = TaskStatus::Completed;
	assert_eq!(cut(&state, auth, now).unwrap(), Some(Cut::Completed));
}

#[tokio::test]
async fn a_repeated_call_gets_its_first_answer_and_a_lost_one_is_reconciled_not_sent_again() {
	let post = json!({"body":"Page 1 differs."});
	let mut fx = Fixture::new(vec![Ok(vec![
		somebody_asks("Which edition?"),
		Do("message_post", post),
		Again,
		Do("file_read", json!({})),
		Again,
		Do("connection_call", json!({"operation":"notify"})),
		Again,
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		assert_eq!(fx.answer(0), fx.answer(1));
		assert_eq!(fx.answer(0).notices[0]["kind"]["excerpt"], "Which edition?");
		assert_eq!(fx.answer(2), fx.answer(3));
		let posted = fx.task().messages.len();
		assert_eq!(posted, 2, "the question and one post");
		{
			let answers = fx.pod.answers.lock().unwrap();
			assert!(matches!(answers[4], Err(Error::Unavailable(_))));
			assert!(matches!(answers[5], Err(Error::Unavailable(_))));
			let invoked = fx.pod.invoked.lock().unwrap();
			let names: Vec<_> = invoked.iter().map(|i| i.call.name.as_str()).collect();
			assert_eq!(names, ["file_read", "file_read", "connection_call"]);
			assert_eq!(invoked[0].id, invoked[1].id);
		}
		// One row for each call that was answered.
		assert_eq!(fx.rows(RunActivityKind::CoordinationCall).len(), 2);
	})
	.await;

	// In another turn the job asks again after its first question has had time to finish.
	let repo = fx.repo.clone();
	fx.pass(Duration::seconds(30));
	OutsideTx::test_root(async |outside| {
		let auth = repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.acquire(fx.space.task_id, fx.space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*repo, auth).await.unwrap().unwrap();
		let call = Call {
			call_id: Uuid::new_v4(),
			name: "connection_call".into(),
			arguments: json!({}),
		};
		let ask = async |outside: &mut OutsideTx| {
			call_tool(
				outside,
				&*repo,
				&*fx.pod,
				auth,
				turn.operation,
				call.clone(),
			)
			.await
		};
		assert!(ask(outside).await.is_err());
		repo.set_time(fx.now + Duration::seconds(59));
		assert!(ask(outside).await.is_err());
		assert!(fx.pod.reconciled.lock().unwrap().is_empty());
		repo.set_time(fx.now + Duration::seconds(60));
		assert_eq!(ask(outside).await.unwrap().result["data"]["sent"], true);
		assert_eq!(ask(outside).await.unwrap().result["data"]["sent"], true);
		assert_eq!(fx.pod.reconciled.lock().unwrap().len(), 1);
		assert_eq!(fx.pod.invoked.lock().unwrap().len(), 4);
	})
	.await;
}

/// Regression: a former version posted the proposal in a transaction of its own. If the answer was
/// lost, the repeated call posted it again.
#[tokio::test]
async fn a_proposal_that_a_former_version_left_open_is_not_posted_again() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth = fx
			.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.acquire(fx.space.task_id, fx.space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let call = Call {
			call_id: Uuid::new_v4(),
			name: "goal_propose".into(),
			arguments: json!({"proposed_text":"Read both editions","reason":"They differ"}),
		};
		let receipt = json!({"call_id":call.call_id, "asked_at":fx.now, "answer":null});
		fx.change(outside, |state, _| {
			let mut exchange = Exchange::load(state, auth)?;
			let open = exchange.turn_mut(turn.operation).unwrap();
			open.receipts.push(serde_json::from_value(receipt)?);
			exchange.save(state, auth)
		})
		.await;
		fx.repo.set_time(fx.now + Duration::seconds(60));
		for _ in 0..2 {
			let answer = call_tool(
				outside,
				&*fx.repo,
				&*fx.pod,
				auth,
				turn.operation,
				call.clone(),
			)
			.await
			.unwrap();
			assert_eq!(answer.result["status"], "uncertain");
		}
		assert!(fx.task().messages.is_empty());
		assert!(fx.pod.reconciled.lock().unwrap().is_empty());
	})
	.await;
}

#[rstest]
#[case::of_its_own_pod("shell", "tool_not_bound")]
#[case::that_would_block_the_turn("task_wait", "tool_not_bound")]
#[case::with_bad_arguments("message_post", "arguments_not_decoded")]
#[tokio::test]
async fn a_refused_call_changes_nothing_and_tells_why(
	#[case] tool: &'static str,
	#[case] code: &str,
) {
	let fx = Fixture::new(vec![Ok(vec![
		Do(tool, json!({"body":7})),
		Again,
		Do("message_post", json!("no object")),
		Do("message_post", json!({"body":"a\0b"})),
		Do("retire", json!({})),
		says(""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(fx.answer(0).result["error"]["code"], code);
		assert_eq!(fx.answer(0), fx.answer(1));
		for index in [2, 3] {
			let result = fx.answer(index).result;
			assert_eq!(result["error"]["code"], "arguments_not_decoded");
		}
		assert!(fx.task().messages.is_empty());
		assert!(fx.pod.invoked.lock().unwrap().is_empty());
		let rows = fx.rows(RunActivityKind::CoordinationCall);
		assert_eq!(rows.len(), 4);
		assert_eq!(rows[0].status.as_deref(), Some("rejected"));
	})
	.await;
}

#[tokio::test]
async fn a_specialist_runs_on_the_engine_of_the_agent_that_made_it() {
	let helper = json!({"agent_id":"page-reader","agent_version":"1.0.0"});
	let fx = Fixture::new(vec![Ok(vec![
		Do(
			"specialist_create",
			json!({"agent":helper,"name":"Reader","instructions":"Compare pages.","uses":{}}),
		),
		Do(
			"help_request",
			json!({"agent":helper,"need":"Find omissions"}),
		),
		Do("retire", json!({})),
		says(""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(fx.answer(1).result["data"]["status"], "joined");
		let state = fx.repo.snapshot();
		let task = &state.tasks[&fx.space.task_id];
		let peer = task.runs.values().find(|run| run.is_task_local_specialist);
		let engine = state.engine(peer.unwrap()).unwrap();
		assert_eq!(engine.harness_kind(), Harness::ClaudeCode.into());
	})
	.await;
}

#[tokio::test]
async fn records_become_rows_once_and_replayed_history_becomes_none() {
	let record = |sequence: u64, method: &str, payload: Value| {
		json!({"actor":"external_agent","source":"live","sequence":sequence,
			"observed_at_unix_ms":1_700_000_000_000_i64,"session_id":"s1","method":method,"payload":payload})
	};
	let update = |sequence, payload| record(sequence, "session/update", payload);
	let mut replayed = update(1, json!({"sessionUpdate":"tool_call","title":"Old"}));
	replayed["source"] = json!("replayed");
	let mut undated = update(
		6,
		json!({"sessionUpdate":"plan","entries":[{"content":"Compare"}]}),
	);
	undated["observed_at_unix_ms"] = Value::Null;
	let options =
		json!([{"optionId":"no","kind":"reject_once"},{"optionId":"yes","kind":"allow_once"}]);
	let permission = |sequence, chosen: &str| {
		record(
			sequence,
			"session/request_permission",
			json!({"toolCall":{"toolCallId":"t2","title":"Read the account"},"options":options,
				"response":{"outcome":{"outcome":"selected","optionId":chosen}}}),
		)
	};
	let batch = vec![
		replayed,
		record(2, "model_reported", json!({"model":"claude-opus-5-6"})),
		update(
			3,
			json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"diff a b\n+x","kind":"execute","status":"pending"}),
		),
		update(
			4,
			json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","content":[]}),
		),
		update(
			5,
			json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"}),
		),
		undated,
		update(
			7,
			json!({"sessionUpdate":"usage_update","used":1200,"size":200_000}),
		),
		update(
			8,
			json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hm"}}),
		),
		permission(9, "no"),
		permission(10, "yes"),
		record(
			11,
			"source_read",
			json!({"tool":"file_read","artifact_id":"a1","version":2,"source_bytes_read":4096}),
		),
		update(
			12,
			json!({"sessionUpdate":"tool_call","toolCallId":"t3","title":"cat ../profile/api\0 /profile/key"}),
		),
	];
	let fx = Fixture::new(vec![Ok(vec![See(batch.clone()), See(batch), says("")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(*fx.pod.cuts.lock().unwrap(), [None, None]);
		let task = fx.task();
		let rows: Vec<_> = task
			.activities
			.iter()
			.map(|row| (row.activity_kind, row.label.as_str(), row.status.as_deref()))
			.collect();
		assert_eq!(
			rows,
			[
				(RunActivityKind::AcpTurnStarted, "claude_code", None),
				(RunActivityKind::ToolCall, "diff a b +x", Some("pending")),
				(RunActivityKind::ToolUpdate, "tool", Some("completed")),
				(RunActivityKind::PlanUpdate, "plan", None),
				(
					RunActivityKind::ToolUpdate,
					"Read the account",
					Some("rejected")
				),
				(RunActivityKind::SourceRead, "file_read", Some("done")),
				(
					RunActivityKind::ToolCall,
					"cat [REDACTED]\u{FFFD} [REDACTED]",
					None
				),
				(
					RunActivityKind::AcpTurnFinished,
					"claude-opus",
					Some("completed")
				),
			]
		);
		assert_eq!(task.activities[1].payload["toolCallId"], "t1");
		assert_eq!(
			task.activities[3].payload["entries"][0]["content"],
			"Compare"
		);
		assert_eq!(task.activities[5].source_bytes_read, 4096);
		assert_eq!(task.activities[5].payload["artifact_id"], "a1");
		assert_eq!(
			Value::Object(task.activities[6].payload.clone()),
			json!({"toolCallId":"t3","has_content":false})
		);
		assert_eq!(task.activities[7].payload["context_used"], 1200);
		let sequences: Vec<_> = task.activities.iter().map(|row| row.sequence).collect();
		assert_eq!(sequences, (0..8).collect::<Vec<_>>());
	})
	.await;
}

/// Claude Code tells the command, its exit code and its output each in a record of its own, and
/// names neither a status nor a title in some of them.
#[tokio::test]
async fn a_call_told_in_pieces_becomes_one_text_to_open() {
	let update = |sequence: u64, payload: Value| {
		json!({"actor":"external_agent","source":"live","sequence":sequence,
			"observed_at_unix_ms":1_700_000_000_000_i64,"session_id":"s1",
			"method":"session/update","payload":payload})
	};
	let text = |text: &str| json!({"type":"content","content":{"type":"text","text":text}});
	let edit = |old: &str, new: &str| json!({"type":"diff","path":"/work/a.rs","oldText":old,"newText":new});
	let file = Uuid::new_v4();
	let copy = format!("/context/files/{file}_v2_book.md");
	let told = [
		json!({"sessionUpdate":"tool_call","toolCallId":"run","name":"Bash","title":"Terminal",
			"kind":"execute","status":"pending","rawInput":{},"content":[]}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"run","name":"Bash","kind":"execute",
			"title":"make test","content":[text("Run the tests")],
			"rawInput":{"command":"make test\nTOKEN=hunter2 ./b","description":"Run the tests"}}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"run","name":"Bash","exitCode":2}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"run","name":"Bash",
			"status":"completed","rawOutput":"1 failed","content":[text("1 failed")]}),
		json!({"sessionUpdate":"tool_call","toolCallId":"edit","name":"Edit","title":"Edit a.rs",
			"kind":"edit","status":"pending","locations":[{"path":"/work/a.rs"}],
			"rawInput":{"file_path":"/work/a.rs"},"content":[edit("a\n","b\n")]}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"edit","name":"Edit",
			"locations":[{"path":"/work/a.rs","line":7}],"content":[edit("a\n","b\nc\n")]}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"edit","name":"Edit","status":"completed"}),
		json!({"sessionUpdate":"tool_call","toolCallId":"own","title":"aidash_coordination: memory_lookup",
			"name":"mcp__aidash_coordination__memory_lookup","kind":"other","status":"pending",
			"rawInput":{"query":"OCR"}}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"own","status":"completed",
			"rawOutput":"Use 300 dpi","content":[text("Use 300 dpi")]}),
		json!({"sessionUpdate":"tool_call","toolCallId":"read","title":"cat","kind":"execute",
			"status":"in_progress","rawInput":{"command":["bash","-lc",format!("cat {copy}")],"cwd":"/work"}}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"read","content":[text("The")]}),
		json!({"sessionUpdate":"tool_call_update","toolCallId":"read","status":"completed",
			"rawOutput":{"stdout":"The book","exit_code":0}}),
	];
	let batch: Vec<_> = (1..)
		.zip(told)
		.map(|(sequence, payload)| update(sequence, payload))
		.collect();
	// The calls go on over two transactions.
	let later = batch[2..].to_vec();
	let fx = Fixture::new(vec![Ok(vec![
		See(batch[..2].to_vec()),
		See(later),
		says(""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let task = fx.task();
		let shown = |id: &str| -> Vec<_> {
			task.activities
				.iter()
				.filter(|row| row.payload.get("toolCallId") == Some(&json!(id)))
				.map(|row| {
					let mut facts = Value::Object(row.payload.clone());
					facts.as_object_mut().unwrap().remove("toolCallId");
					(row.activity_kind, row.status.as_deref(), facts)
				})
				.collect()
		};
		let kept = |id: &str| {
			let mut kept = task
				.activity_contents
				.iter()
				.filter(|content| content.tool_call_id.as_deref() == Some(id));
			let one = kept.next().expect("the call has texts").clone();
			assert!(kept.next().is_none(), "{id} has one row");
			let first = task
				.activities
				.iter()
				.find(|row| row.payload.get("toolCallId") == Some(&json!(id)))
				.unwrap();
			assert_eq!(one.activity_id, first.id);
			one
		};

		use RunActivityKind::{ToolCall, ToolUpdate};
		assert_eq!(
			shown("run"),
			[
				(
					ToolCall,
					Some("pending"),
					json!({"tool_name":"Bash","kind":"execute","has_content":true})
				),
				(
					ToolUpdate,
					None,
					json!({"tool_name":"Bash","kind":"execute","description":"Run the tests",
						"command_preview":"make test","has_content":true})
				),
				(
					ToolUpdate,
					None,
					json!({"tool_name":"Bash","kind":"execute","exit_code":2,"has_content":false})
				),
				(
					ToolUpdate,
					Some("failed"),
					json!({"tool_name":"Bash","kind":"execute","has_content":true})
				),
			]
		);
		let run = kept("run");
		assert_eq!(
			run.input_text.as_deref(),
			Some("make test\nTOKEN=[REDACTED] ./b")
		);
		assert_eq!(run.output_text.as_deref(), Some("1 failed"));

		let edits = shown("edit");
		assert_eq!(edits.len(), 3);
		assert_eq!(edits[0].2["path"], "/work/a.rs");
		assert_eq!(edits[1].2["added_lines"], 2);
		assert_eq!(edits[1].2["removed_lines"], 1);
		assert_eq!(edits[1].2["locations"][0]["line"], 7);
		assert_eq!(edits[2].1, Some("completed"));
		assert!(kept("edit").diff_text.unwrap().contains("+c"));

		let own = shown("own");
		assert_eq!(own.len(), 2);
		assert!(
			own.iter()
				.all(|row| row.2["tool_name"] == "mcp__aidash_coordination__memory_lookup")
		);
		let all = json!(task.activities).to_string() + &format!("{:?}", task.activity_contents);
		assert!(!all.contains("300 dpi"), "a note stays in the Memory");
		assert!(!all.contains("hunter2"));

		assert_eq!(shown("read").len(), 2, "mere output makes no row");
		let read = kept("read");
		assert_eq!(read.input_text, Some(format!("# cwd: /work\ncat {copy}")));
		assert_eq!(read.output_text.as_deref(), Some("The book"));
		// The Workspace has no such file, so nobody can delete it.
		assert!(read.sources.is_empty());
	})
	.await;
}

/// Three failures in a row call for a person, whichever engine they happen in. The model is not
/// late while the harness runs a tool.
#[tokio::test]
async fn an_external_agent_raises_the_same_alerts() {
	let report = |sequence: u64, id: &str, status: &str| {
		json!({"actor":"external_agent","source":"live","sequence":sequence,
			"observed_at_unix_ms":Value::Null,"session_id":"s1","method":"session/update",
			"payload":{"sessionUpdate":"tool_call_update","toolCallId":id,"title":id,
				"kind":"execute","status":status,"rawInput":{"command":id}}})
	};
	let kinds = |state: &WorkspaceState, at: DateTime<Utc>| -> Vec<RunAlertKind> {
		let owner = state.tenant.owner_identity_id;
		let alerts = state.run_alerts(owner, at).unwrap();
		alerts.into_iter().map(|alert| alert.kind).collect()
	};
	let late = Duration::minutes(6);
	let fx = Fixture::new(vec![Ok(vec![
		meanwhile(move |state, _, now| {
			assert_eq!(kinds(state, now + late), [RunAlertKind::ModelReplyOverdue]);
			assert!(kinds(state, now).is_empty());
			Ok(())
		}),
		See(vec![
			report(1, "a", "failed"),
			report(2, "a", "failed"),
			report(3, "b", "failed"),
			report(4, "c", "in_progress"),
		]),
		meanwhile(move |state, _, now| {
			assert!(
				kinds(state, now + late).is_empty(),
				"{:?}",
				kinds(state, now + late)
			);
			Ok(())
		}),
		See(vec![report(5, "c", "failed")]),
		meanwhile(move |state, _, now| {
			assert_eq!(kinds(state, now), [RunAlertKind::ConsecutiveToolFailures]);
			assert_eq!(kinds(state, now + late).len(), 2);
			Ok(())
		}),
		says(""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
	})
	.await;
}

#[tokio::test]
async fn a_lost_turn_is_told_again_and_the_fifth_in_a_row_fails_the_run() {
	let mut fx = Fixture::new(vec![Ok(vec![somebody_asks("Which edition?")])]);
	OutsideTx::test_root(async |outside| {
		for turn in 1..=5 {
			let phase = fx.work(outside).await;
			let prompts = fx.turns();
			assert_eq!(prompts.len(), turn);
			let prompt = &prompts[turn - 1];
			assert_eq!(prompt.session, None);
			assert!(prompt.prompt.contains("differences"));
			assert_eq!(prompt.prompt.contains("previous_turn_broke_off"), turn > 1);
			assert_eq!(prompt.prompt.contains("Which edition?"), turn > 1);
			if turn == 5 {
				assert_eq!(phase, RunPhase::Failed);
				break;
			}
			assert_eq!(phase, RunPhase::WaitingForOperation);
			assert_eq!(fx.demand(outside).await, 0);
			fx.pass(Duration::seconds(30));
			assert_eq!(fx.demand(outside).await, 1);
			fx.then(vec![]);
		}
		let rows = fx.rows(RunActivityKind::AcpTurnFinished);
		assert_eq!(rows[0].status.as_deref(), Some("failed: lost"));
	})
	.await;
}

#[tokio::test]
async fn a_turn_that_never_left_costs_nothing_and_is_sent_as_it_was() {
	let throttle = ProviderThrottle {
		status: 429,
		retry_after: Some(std::time::Duration::from_secs(12)),
		reason: "no Pod is free".into(),
	};
	let mut fx = Fixture::new(vec![
		Err(Error::Port(Box::new(throttle))),
		Ok(vec![says("Done.")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		fx.pass(Duration::seconds(11));
		assert_eq!(fx.demand(outside).await, 0);
		fx.pass(Duration::seconds(1));
		assert_eq!(fx.demand(outside).await, 1);
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[0].prompt, turns[1].prompt);
		assert_ne!(turns[0].operation, turns[1].operation);
		let state = fx.repo.snapshot();
		let unsent = &state.reservations[&attempt(turns[0].operation)];
		assert_eq!(unsent.state, ReservationState::Rejected);
	})
	.await;
}

/// How long the Run waits after each kind of end, or that it does not go on.
#[rstest]
#[case::busy(json!({"reason":"rate_limited","retry_after_secs":7}), Some(7))]
#[case::busy_without_a_time(json!({"reason":"service_unavailable"}), Some(30))]
#[case::a_long_time(json!({"reason":"rate_limited","retry_after_secs":u64::MAX}), Some(60))]
#[case::allowance_for_days(json!({"reason":"allowance_exhausted","resets_at_unix":4_000_000_000_i64}), Some(3_600))]
#[case::key_refused(json!({"reason":"api_key_rejected"}), Some(60))]
#[case::out_of_order(json!({"reason":"protocol_error"}), Some(30))]
#[case::too_old(json!({"reason":"unsupported_protocol"}), None)]
#[tokio::test]
async fn a_failed_turn_waits_as_long_as_its_reason_says(
	#[case] failure: Value,
	#[case] waits: Option<i64>,
) {
	let mut failed = failure;
	failed["status"] = json!("failed");
	failed["prompt_queued"] = json!(false);
	let mut fx = Fixture::new(vec![Ok(vec![reply(failed, "")])]);
	OutsideTx::test_root(async |outside| {
		let phase = fx.work(outside).await;
		let Some(waits) = waits else {
			assert_eq!(phase, RunPhase::Failed);
			return;
		};
		assert_eq!(phase, RunPhase::WaitingForOperation);
		fx.pass(Duration::seconds(waits - 1));
		assert_eq!(fx.demand(outside).await, 0);
		fx.pass(Duration::seconds(1));
		assert_eq!(fx.demand(outside).await, 1);
		fx.then(vec![says("Done.")]);
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[0].prompt, turns[1].prompt, "nothing of it was read");
	})
	.await;
}

#[rstest]
#[case::out_of_tokens(reply(json!({"status":"stopped","reason":"max_tokens"}), "So far"), true)]
#[case::session_gone(reply(json!({"status":"failed","reason":"restoration_unsupported","prompt_queued":false}), ""), false)]
#[tokio::test]
async fn a_turn_that_was_cut_short_goes_on_at_once(#[case] end: Act, #[case] keeps_session: bool) {
	let fx = Fixture::new(vec![Ok(vec![end]), Ok(vec![says("Done.")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[1].session.is_some(), keeps_session);
		assert_eq!(
			turns[1].prompt == "Go on with the current Goal.",
			keeps_session
		);
	})
	.await;
}

#[tokio::test]
async fn a_revoked_connection_parks_the_run_until_it_is_connected_again() {
	let fx = Fixture::new(vec![
		Ok(vec![fails("api_key_rejected")]),
		Ok(vec![says("Done.")]),
	]);
	let (tenant, connection) = (fx.repo.snapshot().tenant.id, fx.connection);
	OutsideTx::test_root(async |outside| {
		aidash_application::tenants::change_tenant(
			outside,
			&*fx.repo,
			tenant,
			move |state, now| state.connection_refused(connection, now, now),
		)
		.await
		.unwrap();
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		assert!(fx.turns().is_empty(), "nothing starts without a payer");
		assert_eq!(fx.demand(outside).await, 0);
		let owner = fx.owner;
		aidash_application::tenants::change_tenant(
			outside,
			&*fx.repo,
			tenant,
			move |state, now| state.connect(owner, connection, None, now),
		)
		.await
		.unwrap();
		assert_eq!(fx.demand(outside).await, 1);
	})
	.await;
}

/// Its Worker is gone, but the job may still be saving what it did.
#[rstest]
#[case::the_report_comes_late(true)]
#[case::the_report_never_comes(false)]
#[tokio::test]
async fn the_next_worker_waits_for_the_report_of_a_turn_that_was_left(#[case] reports: bool) {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let space = fx.space;
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.acquire(space.task_id, space.run_id, "gone", LEASE, now)
			})
			.await
			.unwrap();
		let left = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		if reports {
			fx.repo
				.transact_task(outside, auth.workspace_id, auth.task_id, |state, now| {
					stage_work(
						state,
						auth,
						left.operation,
						1,
						aidash_domain::capabilities::Digest::from_bytes([1; 32]),
						now,
					)
				})
				.await
				.unwrap();
		}
		fx.pass(LEASE);
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		assert!(fx.turns().is_empty());
		if reports {
			let End(completion) = fails("cancelled") else {
				unreachable!()
			};
			let completion = serde_json::from_value(completion).unwrap();
			complete(outside, &*fx.repo, auth, left.operation, completion)
				.await
				.unwrap();
			fx.pass(Duration::seconds(60));
		} else {
			fx.pass(Duration::seconds(60));
			assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
			fx.pass(Duration::seconds(30));
		}
		fx.then(vec![says("Done.")]);
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turn = &fx.turns()[0];
		assert_eq!(turn.session.is_some(), reports);
		assert_eq!(turn.prompt.contains("previous_turn_broke_off"), !reports);
	})
	.await;
}

fn answered(tokens: u64, nanocredits: i64) -> UsageOutcome {
	UsageOutcome::Completed(ReportedUsage {
		input_tokens: Some(tokens),
		output_tokens: Some(5),
		cost: Some(ProviderCost {
			nanocredits,
			upstream_nanocredits: None,
		}),
		provider_identity: Some(ProviderIdentity {
			reported_model: Some("claude-opus-5-6".into()),
			..Default::default()
		}),
		..Default::default()
	})
}

#[tokio::test]
async fn each_model_request_is_written_down_and_settled_once() {
	let fx = Fixture::new(vec![Ok(vec![
		Ask(answered(900, 40)),
		Ask(UsageOutcome::Unknown),
		Ask(UsageOutcome::not_dispatched()),
		says("Done."),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		{
			let grants = fx.pod.grants.lock().unwrap();
			let grant = grants[0].as_ref().unwrap();
			assert_eq!(grant.destination, HOST);
			assert_eq!(grant.payer, GrantPayer::Connection(fx.connection));
			assert_eq!(grant.expires_at, fx.now + LEASE);
		}
		let state = fx.repo.snapshot();
		let spending = state.spending(fx.now);
		assert_eq!(
			spending,
			Spending {
				spent_nanocredits: 40,
				unknown_cost_calls: 1,
				included_calls: 0,
				input_tokens: 900,
				output_tokens: 5,
			},
			"the turn around them adds nothing"
		);
		assert_eq!(fx.rows(RunActivityKind::DispatchStarted).len(), 3);
		let finished = fx.rows(RunActivityKind::DispatchFinished);
		let shown: Vec<_> = finished
			.iter()
			.map(|row| {
				(
					row.status.as_deref().unwrap(),
					row.input_tokens,
					row.cost_nanocredits,
				)
			})
			.collect();
		assert_eq!(
			shown,
			[
				("completed", Some(900), Some(40)),
				("unknown", None, None),
				("rejected", None, None)
			]
		);
		assert_eq!(finished[0].label, "claude-opus-5-6");
	})
	.await;
}

/// The reservation of a turn stands for no call of a model, so its end is not that of one.
#[tokio::test]
async fn only_the_requests_of_a_turn_that_died_with_its_worker_end_as_calls() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let space = fx.space;
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.acquire(space.task_id, space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let request = AttemptId::from(Uuid::new_v4());
		admit_request(outside, &*fx.repo, auth, turn.operation, Some(request))
			.await
			.unwrap();
		let lost = fx
			.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.reconcile_stale_dispatches(now + LEASE)
			})
			.await
			.unwrap();
		assert_eq!(lost.len(), 2);
		assert!(lost.contains(&attempt(turn.operation)));
		let ends = fx.rows(RunActivityKind::DispatchFinished);
		assert_eq!(ends.len(), 1);
		assert_eq!(ends[0].payload["attempt_id"], json!(request));
		assert_eq!(ends[0].status.as_deref(), Some("unknown"));
	})
	.await;
}

#[tokio::test]
async fn the_gateway_serves_only_the_open_turn_of_a_connection_that_still_permits_it() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let space = fx.space;
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.acquire(space.task_id, space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let ask = async |outside: &mut OutsideTx, auth, operation| {
			admit_request(outside, &*fx.repo, auth, operation, None).await
		};
		ask(outside, auth, turn.operation).await.unwrap();
		let mut late = auth;
		late.generation = ExecutionGeneration::FIRST;
		assert!(ask(outside, late, turn.operation).await.is_err());
		let other = Uuid::new_v4().into();
		assert!(ask(outside, auth, other).await.is_err());
		assert!(fx.rows(RunActivityKind::DispatchStarted).is_empty());

		let foreign = AttemptId::from(Uuid::new_v4());
		let settled =
			settle_request(outside, &*fx.repo, auth, foreign, UsageOutcome::Unknown).await;
		assert!(settled.unwrap_err().is_forbidden());

		let (tenant, connection) = (fx.repo.snapshot().tenant.id, fx.connection);
		aidash_application::tenants::change_tenant(outside, &*fx.repo, tenant, move |state, _| {
			let connection = state.registry.connections.get_mut(&connection).unwrap();
			connection.scope.operations = ["messages.read".to_owned()].into();
			Ok(())
		})
		.await
		.unwrap();
		assert!(ask(outside, auth, turn.operation).await.is_err());
	})
	.await;
}

/// Regression: a proposal was posted in a transaction before the one that kept its receipt.
#[tokio::test]
async fn a_goal_proposal_is_posted_together_with_its_receipt() {
	let fx = Fixture::new(vec![Ok(vec![
		Do(
			"goal_propose",
			json!({"proposed_text":"Read both editions","reason":"They differ"}),
		),
		Again,
		Do("retire", json!({})),
		says(""),
	])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert!(fx.pod.invoked.lock().unwrap().is_empty());
		let messages = fx.task().messages;
		assert_eq!(messages.len(), 1);
		assert_eq!(fx.answer(0).result["data"], json!(messages[0]));
		assert_eq!(fx.answer(0), fx.answer(1));
	})
	.await;
}

/// Regression: only the last 32 calls of a turn kept their receipts, whatever they had done. A
/// proposal that was sent again after them was posted twice.
#[tokio::test]
async fn a_long_turn_forgets_what_it_read_before_what_it_changed() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth = fx
			.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.acquire(fx.space.task_id, fx.space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let ask = async |outside: &mut OutsideTx, call: &Call| {
			call_tool(
				outside,
				&*fx.repo,
				&*fx.pod,
				auth,
				turn.operation,
				call.clone(),
			)
			.await
			.unwrap()
		};
		let call = |name: &str, arguments: Value| Call {
			call_id: Uuid::new_v4(),
			name: name.into(),
			arguments,
		};
		let proposal = call(
			"goal_propose",
			json!({"proposed_text":"Read both editions","reason":"They differ"}),
		);
		let post = call("message_post", json!({"body":"Page 1 differs."}));
		let first = [ask(outside, &proposal).await, ask(outside, &post).await];
		for page in 0..tools::MOST_RECEIPTS + 8 {
			// Its answer is kept too, but it is still only something read.
			ask(outside, &call("message_read", json!({"limit":1}))).await;
			if page % 16 == 0 {
				let body = format!("Page {page} is the same.");
				ask(outside, &call("message_post", json!({"body":body}))).await;
			}
		}
		let posted = fx.task().messages.len();
		assert_eq!(ask(outside, &proposal).await, first[0]);
		assert_eq!(ask(outside, &post).await, first[1]);
		assert_eq!(fx.task().messages.len(), posted);

		let state = fx.repo.snapshot();
		let mut exchange = Exchange::load(&state, auth).unwrap();
		let kept = exchange.turn_mut(turn.operation).unwrap().receipts.len();
		assert_eq!(kept, tools::MOST_RECEIPTS);
	})
	.await;
}

/// Regression: a turn with 512 changes forgot the oldest one with the next call, so sending that one
/// again changed something twice.
#[tokio::test]
async fn a_turn_never_forgets_what_it_changed() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth = fx
			.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.acquire(fx.space.task_id, fx.space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let ask = async |outside: &mut OutsideTx, call: &Call| {
			let call = call.clone();
			call_tool(outside, &*fx.repo, &*fx.pod, auth, turn.operation, call)
				.await
				.unwrap()
		};
		let call = |name: &str, arguments: Value| Call {
			call_id: Uuid::new_v4(),
			name: name.into(),
			arguments,
		};
		let post = call("message_post", json!({"body":"Page 1 differs."}));
		let first = ask(outside, &post).await;
		for page in 0..tools::MOST_RECEIPTS + 2 {
			let body = format!("Page {page} is the same.");
			ask(outside, &call("message_post", json!({"body":body}))).await;
			if page % 64 == 0 {
				ask(outside, &call("participant_list", json!({}))).await;
			}
		}
		let posted = fx.task().messages.len();
		assert_eq!(ask(outside, &post).await, first);
		assert_eq!(fx.task().messages.len(), posted);
	})
	.await;
}

/// Regression: a turn that was open while Aidash was updated could neither go on nor end, because
/// its receipts did not say yet whether the call had only read something.
#[tokio::test]
async fn a_turn_that_an_earlier_version_opened_goes_on_and_ends() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let space = fx.space;
		let auth = fx
			.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.acquire(space.task_id, space.run_id, "host", LEASE, now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*fx.repo, auth).await.unwrap().unwrap();
		let post = Call {
			call_id: Uuid::new_v4(),
			name: "message_post".into(),
			arguments: json!({"body":"Page 1 differs."}),
		};
		let ask = async |outside: &mut OutsideTx| {
			let call = post.clone();
			call_tool(outside, &*fx.repo, &*fx.pod, auth, turn.operation, call)
				.await
				.unwrap()
		};
		let first = ask(outside).await;
		fx.repo
			.transact(outside, space.workspace_id, move |state, _| {
				let contexts = &mut state.task_mut(space.task_id)?.contexts;
				let exchange = &mut contexts.get_mut(&space.run_id).unwrap()[CONTEXT];
				let mut forget = |at: &str, fields: &[&str]| {
					let part = exchange.pointer_mut(at).unwrap().as_object_mut().unwrap();
					for field in fields {
						assert!(part.remove(*field).is_some(), "{at}/{field}");
					}
				};
				forget("", &["context_window", "restore_input"]);
				forget(
					"/open",
					&[
						"calls",
						"active_gateway_attempts",
						"urgent_cancel",
						"deferred_urgent_count",
						"deferred_since",
						"deferred_ids",
						"deferral_latency_ms",
					],
				);
				forget("/open/receipts/0/answer", &["is_read"]);
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(ask(outside).await, first);
		assert_eq!(fx.task().messages.len(), 1);

		let Act::End(completion) = says("done") else {
			unreachable!()
		};
		let completion = serde_json::from_value(completion).unwrap();
		complete(outside, &*fx.repo, auth, turn.operation, completion)
			.await
			.unwrap();
		assert_eq!(fx.rows(RunActivityKind::AcpTurnFinished).len(), 1);
	})
	.await;
}

#[test]
fn a_repeated_work_upload_keeps_the_last_distinct_checkpoint() {
	let mut copies = WorkCheckpoints::default();
	for (i, digest) in ["one", "two", "two"].into_iter().enumerate() {
		copies.commit(WorkCopy {
			operation: Uuid::new_v4().into(),
			size: i as u64,
			saved_at: Utc::now(),
			digest: digest.to_owned(),
		});
	}
	assert_eq!(copies.latest.unwrap().size, 2);
	assert_eq!(copies.fallback.unwrap().size, 0);
}

#[tokio::test]
async fn external_recall_is_data_at_the_end_of_the_turn() {
	let fx = Fixture::new(vec![Ok(vec![says("Done")])]);
	OutsideTx::test_root(async |outside| {
		fx.change(outside, |state, now| {
			state.create_note(
				aidash_domain::identity::Principal::Person(state.tenant.owner_identity_id),
				aidash_domain::NoteContent {
					title: "List the differences".into(),
					body: "Use the margin index".into(),
					tags: Default::default(),
				},
				None,
				now,
			)?;
			Ok(())
		})
		.await;
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turn = &fx.turns()[0];
		assert!(turn.prompt.starts_with("Compare the editions."));
		assert!(turn.prompt.contains("Use the margin index"));
	})
	.await;
}

/// ADR 0298: Antigravity personal-subscription turns reserve `Payment::Included`, refuse
/// `/v3/external-agent-gateway` grants, and record `Report.usage` (`input_tokens`,
/// `cache_read_tokens`, `output_tokens`) into `inference_attempts` and `RunActivity`.
#[tokio::test]
async fn antigravity_subscription_turn_records_included_usage_and_cache_reads() {
	use aidash_application::registry::Subscription;
	use aidash_domain::{
		budgets::{Charge, Payment},
		external_agent::Harness,
	};

	let now = DateTime::UNIX_EPOCH;
	let (mut state, space, _) = visited(now);
	Arc::make_mut(&mut state.tenant).kind = aidash_domain::TenantKind::Personal;
	let owner = state.tenant.owner_identity_id;
	let agy_ref = AgentRef {
		agent_id: "agy-sub".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		tenant.register_agent(
			owner,
			NewSpecialist {
				agent: agy_ref.clone(),
				name: "Agy Sub".into(),
				instructions: "Summarize cleanly.".into(),
				engine: AgentEngine::ExternalAcp {
					harness: Harness::Antigravity,
					model: Some("gemini-3.1-pro".into()),
					connection_id: None,
				},
				uses: Default::default(),
			},
			now,
		)
	})
	.unwrap();
	// Without an active Antigravity profile subscription, the Run parks waiting for sign-in.
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id: state.workspace.id,
		requester: owner,
		title: "Agy task".into(),
		goal: GoalText::parse("Analyze files").unwrap(),
		limits: TaskLimits {
			initial_participants: 1,
			..Default::default()
		},
		duty_event_id: None,
	};
	let task_id = state.start_task(task, &[agy_ref], now).unwrap();
	let run_id = *state.tasks[&task_id].runs.keys().next().unwrap();
	let repo = Arc::new(MemoryRepository::new(state));
	OutsideTx::test_root(async |outside| {
		let auth = repo
			.transact(outside, space.workspace_id, |state, now| {
				state.acquire(task_id, run_id, "worker", Duration::minutes(5), now)
			})
			.await
			.unwrap();
		// Unbound Antigravity subscription parks instead of opening a turn.
		assert!(open(outside, &*repo, auth).await.unwrap().is_none());
		let phase = repo
			.read_workspace(outside, space.workspace_id, |state, _| {
				Ok(state.task(task_id)?.run(run_id)?.phase)
			})
			.await
			.unwrap();
		assert_eq!(phase, RunPhase::WaitingForOperation);

		// Activate the Antigravity subscription on the Tenant, settle waits, reacquire, and run a turn.
		let tenant_id = repo.snapshot().tenant.id;
		aidash_application::ports::TenantRepository::transact_tenant(
			&*repo,
			outside,
			tenant_id,
			|tenant, _| {
				tenant
					.registry
					.subscriptions
					.insert(Subscription::ExternalAgent(Harness::Antigravity));
				Ok(())
			},
		)
		.await
		.unwrap();
		let auth = repo
			.transact(outside, space.workspace_id, |state, now| {
				state.apply_tenant_changes(now)?;
				state.acquire(task_id, run_id, "worker", Duration::minutes(5), now)
			})
			.await
			.unwrap();
		let turn = open(outside, &*repo, auth).await.unwrap().unwrap();
		assert_eq!(turn.auth_mode, ExternalAgentAuthMode::SubscriptionOAuth);
		assert_eq!(turn.agent.harness, Harness::Antigravity);
		// Antigravity subscription turns must never obtain an Egress gateway grant.
		assert!(matches!(
			admit_request(outside, &*repo, auth, turn.operation, None).await,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		));

		let completion: Completion = serde_json::from_value(json!({
			"reply": {
				"status": "stopped",
				"reason": "end_turn",
				"session": "agy-sess-1",
				"model": "gemini-3.1-pro",
				"prompt_queued": true,
				"final_text": "All done.",
				"usage": {
					"input_tokens": 12_000,
					"cache_read_tokens": 9_600,
					"cache_write_tokens": 0,
					"output_tokens": 850,
					"thinking_tokens": 210
				}
			},
			"write_back_failed": []
		}))
		.unwrap();
		complete(outside, &*repo, auth, turn.operation, completion)
			.await
			.unwrap();

		let (payment, charge, input, cache_read, output, activity_usage) = repo
			.read_workspace(outside, space.workspace_id, |state, _| {
				let id = attempt(turn.operation);
				let res = &state.reservations[&id];
				let usage = &state.inference_usage[&id];
				let finished = state
					.task(task_id)?
					.activities
					.iter()
					.find(|a| {
						a.run_id == run_id && a.activity_kind == RunActivityKind::AcpTurnFinished
					})
					.unwrap();
				Ok((
					res.payment,
					res.charge(),
					usage.input_tokens,
					usage.cache_read_tokens,
					usage.output_tokens,
					(
						finished.input_tokens,
						finished.output_tokens,
						finished.payload.get("cache_read_tokens").cloned(),
						finished.payload.get("thinking_tokens").cloned(),
					),
				))
			})
			.await
			.unwrap();
		assert_eq!(payment, Payment::Included);
		assert_eq!(charge, Charge::Included);
		assert_eq!(input, Some(12_000));
		assert_eq!(cache_read, Some(9_600));
		assert_eq!(output, Some(850));
		assert_eq!(
			activity_usage,
			(
				Some(12_000),
				Some(850),
				Some(json!(9_600)),
				Some(json!(210))
			)
		);
	})
	.await;
}

/// ADR 0298: When Egress gateway sub-attempts fired during a turn (and already settled),
/// `Report.usage` must NOT be recorded onto the outer turn reservation to prevent double-counting.
#[tokio::test]
async fn gateway_metered_turn_ignores_report_usage_to_avoid_double_counting() {
	use aidash_domain::provider::usage::{ReportedUsage, UsageOutcome};

	let now = DateTime::UNIX_EPOCH;
	let (state, space, _) = visited(now);
	let repo = Arc::new(MemoryRepository::new(state));
	OutsideTx::test_root(async |outside| {
		let auth = repo
			.transact(outside, space.workspace_id, |state, now| {
				state.acquire(
					space.task_id,
					space.run_id,
					"worker",
					Duration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		let turn = open(outside, &*repo, auth).await.unwrap().unwrap();
		let gw_attempt = AttemptId::from(Uuid::new_v4());
		admit_request(outside, &*repo, auth, turn.operation, Some(gw_attempt))
			.await
			.unwrap();
		settle_request(
			outside,
			&*repo,
			auth,
			gw_attempt,
			UsageOutcome::Completed(ReportedUsage {
				input_tokens: Some(1_000),
				cache_read_tokens: Some(600),
				output_tokens: Some(200),
				..Default::default()
			}),
		)
		.await
		.unwrap();

		let completion: Completion = serde_json::from_value(json!({
			"reply": {
				"status": "stopped",
				"reason": "end_turn",
				"session": "s1",
				"prompt_queued": true,
				"final_text": "Done",
				"usage": {
					"input_tokens": 1_000,
					"cache_read_tokens": 600,
					"output_tokens": 200
				}
			},
			"write_back_failed": []
		}))
		.unwrap();
		complete(outside, &*repo, auth, turn.operation, completion)
			.await
			.unwrap();

		let (outer, inner) = repo
			.read_workspace(outside, space.workspace_id, |state, _| {
				let outer = &state.inference_usage[&attempt(turn.operation)];
				let inner = &state.inference_usage[&gw_attempt];
				Ok((
					(
						outer.input_tokens,
						outer.cache_read_tokens,
						outer.output_tokens,
					),
					(
						inner.input_tokens,
						inner.cache_read_tokens,
						inner.output_tokens,
					),
				))
			})
			.await
			.unwrap();
		assert_eq!(outer, (None, None, None));
		assert_eq!(inner, (Some(1_000), Some(600), Some(200)));
	})
	.await;
}
