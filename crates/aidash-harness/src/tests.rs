mod long_runs;

use super::*;

mod notices;
mod upgrade;
use crate::{
	agent::Progress,
	execution::terminal::{self, OutcomeSink},
	recovery::{SaveError, ScratchStorage},
};
use aidash_application::{
	Error,
	coordination::{Outcome, WorkspaceState},
	model_calls::PlanRetry,
	ports::{NoProgress, WorkspaceRepository},
	test_support::{MemoryRepository, connect_model, in_tenant, participants},
};
use aidash_domain::{
	CheckpointLedger, CheckpointPurpose, CheckpointRecord, NoteContent, RunKind, RunPhase,
	SaveFailureKind, ScratchSpace, StoredArchive, TaskStatus,
	budgets::{Charge, ReservationState},
	identity::Principal,
	ids::ConnectionId,
	notice::Interrupt,
	projection::native::{NativeMessage, Source},
	provider::{
		ModelContext, ModelRequest, ModelResponse,
		usage::{ProviderCost, ReportedUsage},
	},
	task::Leave,
	tool::{ArgumentRefusal, BuiltinTool},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
	collections::{BTreeSet, VecDeque},
	sync::{
		Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::Duration,
};
use tokio::{sync::watch, time::Instant};

mod worker;

#[derive(Default)]
struct Transport {
	prompts: Mutex<Vec<ModelRequest>>,
	replies: Mutex<VecDeque<Result<ModelResponse>>>,
	refresh: AtomicBool,
	started: tokio::sync::Notify,
	resume: tokio::sync::Notify,
}
impl Transport {
	fn reply(&self, calls: Vec<ToolCall>, text: &str) {
		self.replies.lock().unwrap().push_back(Ok(ModelResponse {
			tool_calls: calls,
			text: text.into(),
			usage_complete: true,
			reported: ReportedUsage {
				cost: Some(ProviderCost {
					nanocredits: 7,
					upstream_nanocredits: None,
				}),
				..Default::default()
			},
			..Default::default()
		}));
	}
}
#[async_trait]
impl ModelProvider for Transport {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		request: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		self.prompts.lock().unwrap().push(request);
		self.started.notify_one();
		let next = self.replies.lock().unwrap().pop_front();
		match next {
			Some(result) => result,
			None => {
				self.resume.notified().await;
				self.replies
					.lock()
					.unwrap()
					.pop_front()
					.expect("a delayed model reply")
			}
		}
	}
	async fn infer_attempt(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut PlanRetry,
	) -> Result<ModelResponse> {
		if self.refresh.swap(false, Ordering::SeqCst) {
			return Err(
				retry.refreshed(request, std::time::Instant::now() + Duration::from_secs(60))
			);
		}
		self.infer(outside, request, progress).await
	}
}

#[derive(Default)]
struct Environment {
	model: Arc<Transport>,
	/// What pays for the model calls. Without it they need no key.
	connection: Option<ConnectionId>,
	cache_keys: Mutex<Option<CacheKeys>>,
	/// What every tool returns, in place of a few pages.
	read: Mutex<Option<Value>>,
	invoked: Mutex<Vec<Invocation>>,
	reconciled: Mutex<Vec<Invocation>>,
	/// The next Worker that asks what became of a call ends before it learns it.
	is_cut_off: AtomicBool,
}
#[async_trait]
impl Runtime for Environment {
	fn free_slots(&self) -> u64 {
		1
	}

	async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
		let tools = [
			"message_post",
			"message_read",
			"participant_list",
			"peer_wait",
			"candidate_submit",
			"help_request",
			"specialist_create",
			"work_claim",
			"retire",
			"file_read",
			"human_request",
			"memory_lookup",
			"notify",
			"slow_tool",
			"goal_propose",
			"connection_request",
			"duty_create",
			"duty_update",
		]
		.into_iter()
		.map(|name| ToolSpec {
			name: name.into(),
			description: name.into(),
			parameters: json!({"type":"object"}),
		})
		.collect();
		Ok(Binding {
			route: aidash_application::coordination::InferenceRoute {
				model: "reader".into(),
				connection_id: self.connection,
			},
			instructions: "Inspect missing pages.".into(),
			input_format: InputFormat::Chat,
			max_output_tokens: None,
			context_window: 1_000_000,
			cache_keys: self.cache_keys.lock().unwrap().clone(),
			cache_breakpoints: false,
			tools,
			provider: self.model.clone(),
			progress: Arc::new(NoProgress),
		})
	}
	async fn invoke(&self, _: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		let lost = invocation.call.name == "notify";
		let waits = invocation.call.name == "slow_tool";
		self.invoked.lock().unwrap().push(invocation);
		if waits {
			return Ok(ToolOutcome::WaitingForEvent("receipt".into()));
		}
		if lost {
			return Err(Error::Unavailable("transport failed".into()));
		}
		Ok(ToolOutcome::Read {
			result: AgentResult::Done {
				data: self
					.read
					.lock()
					.unwrap()
					.clone()
					.unwrap_or_else(|| json!({"pages":[1,2,4]})),
			},
			source_bytes: 42,
		})
	}
	async fn reconcile(&self, _: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		self.reconciled.lock().unwrap().push(invocation);
		if self.is_cut_off.swap(false, Ordering::SeqCst) {
			return Err(Error::Unavailable("transport failed".into()));
		}
		Ok(match self.read.lock().unwrap().clone() {
			Some(data) => ToolOutcome::Returned(AgentResult::Done { data }),
			None => ToolOutcome::WaitingForEvent("receipt".into()),
		})
	}
	async fn take_turn(&self, _: &mut OutsideTx, _: acp::Turn) -> Result<()> {
		unreachable!("no External Agent works here")
	}
}

#[derive(Default)]
pub(crate) struct Storage {
	/// Whether the next lease finds no volume, as on another Worker Pod.
	pub(crate) is_gone: AtomicBool,
	damaged: Mutex<BTreeSet<Uuid>>,
	mounted: Mutex<Vec<Option<Uuid>>>,
	purged: Mutex<Vec<ScratchSpace>>,
	/// The step that each saved copy goes through.
	saved: Mutex<std::collections::HashMap<Uuid, u64>>,
	/// The last step before the files changed.
	unchanged_through: AtomicU64,
	/// Whose person sends an Urgent Notice while the copy of this step is saved.
	urgent_during: Mutex<Option<(u64, Arc<MemoryRepository>)>>,
	is_broken: AtomicBool,
	refused: Mutex<Option<SaveFailureKind>>,
	fail_mount_once: AtomicBool,
	hang_on_step: AtomicU64,
	failed_copies: AtomicU64,
}
impl Storage {
	fn digest(&self, step: u64) -> String {
		let is_old = step <= self.unchanged_through.load(Ordering::SeqCst);
		if is_old { "e" } else { "f" }.repeat(64)
	}
}
#[async_trait]
impl ScratchStorage for Storage {
	async fn is_mounted(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<bool> {
		Ok(!self.is_gone.swap(false, Ordering::SeqCst))
	}
	async fn verify(
		&self,
		_: &mut OutsideTx,
		_: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		Ok(!self.damaged.lock().unwrap().contains(&record.id))
	}
	async fn mount(
		&self,
		_: &mut OutsideTx,
		_: RunAuthority,
		copy: Option<&CheckpointRecord>,
	) -> Result<()> {
		if self.fail_mount_once.swap(false, Ordering::SeqCst) {
			return Err(Error::Unavailable("mount interrupted".into()));
		}
		self.mounted.lock().unwrap().push(copy.map(|copy| copy.id));
		Ok(())
	}
	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		if step != 0 && self.hang_on_step.load(Ordering::SeqCst) == step {
			// Exercise a real lent OutsideTx I/O operation so timeout must not poison the token.
			return outside
				.exclusive(async || std::future::pending().await)
				.await;
		}
		if let Some(kind) = self.refused.lock().unwrap().clone() {
			self.failed_copies.fetch_add(1, Ordering::SeqCst);
			return Err(SaveError::Refused(kind));
		}
		if self.is_broken.load(Ordering::SeqCst) {
			self.failed_copies.fetch_add(1, Ordering::SeqCst);
			return Err(Error::Unavailable("no blob store".into()).into());
		}
		let id = Uuid::new_v4();
		self.saved.lock().unwrap().insert(id, step);
		let urgent = self
			.urgent_during
			.lock()
			.unwrap()
			.take_if(|(during, _)| *during == step);
		if let Some((_, repo)) = urgent {
			repo.transact(outside, auth.workspace_id, |state, now| {
				let owner = state.tenant.owner_identity_id;
				let notice = notices::urgent(auth.run_id, "the premise is wrong");
				state.post_person(owner, auth.task_id, notice, now)
			})
			.await?;
		}
		let sha256 = self.digest(step);
		Ok(CheckpointRecord {
			id,
			purpose,
			through_step: step,
			generation: auth.generation,
			bytes: 1,
			archive: StoredArchive {
				sha256: sha256.clone(),
				size: 1,
				generation: 2,
			},
			sha256,
			saved_at: Utc::now(),
			excluded: vec!["node_modules/".into()],
			excluded_more: 0,
			image_digest: None,
		})
	}
	async fn purge(&self, _: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		self.purged.lock().unwrap().push(space);
		Ok(())
	}
}

struct Delivery(Mutex<Vec<Outcome>>);
#[async_trait]
impl OutcomeSink for Delivery {
	async fn deliver(&self, _: &mut OutsideTx, outcome: Outcome) -> Result<()> {
		let mut attempts = self.0.lock().unwrap();
		attempts.push(outcome);
		if attempts.len() == 1 {
			return Err(Error::Unavailable("lost receipt".into()));
		}
		Ok(())
	}
}

struct Fixture {
	repo: Arc<MemoryRepository>,
	runtime: Arc<Environment>,
	storage: Arc<Storage>,
	space: ScratchSpace,
	worker: Arc<Worker<MemoryRepository>>,
	drain: watch::Sender<bool>,
}
impl Fixture {
	fn new(steps: u16) -> Self {
		let now = Utc::now();
		let (state, leased) = participants(1, now);
		Self::of(state, leased[0], None, steps, now)
	}

	/// The same, but a Connection pays for each call of the Run's Model.
	fn metered(steps: u16) -> Self {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		let (connection, paid) = connect_model(&mut state, now);
		in_tenant(&mut state, now, |tenant| {
			let definition = tenant.registry.models[&paid].definition.clone();
			for model in tenant.registry.models.values_mut() {
				model.connection_id = Some(connection);
				model.definition = definition.clone();
			}
			Ok(())
		})
		.unwrap();
		Self::of(state, leased[0], Some(connection), steps, now)
	}

	fn of(
		mut state: WorkspaceState,
		auth: RunAuthority,
		connection: Option<ConnectionId>,
		steps: u16,
		now: DateTime<Utc>,
	) -> Self {
		state.leave(auth, Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: auth.workspace_id,
			task_id: auth.task_id,
			run_id: auth.run_id,
		};
		let repo = Arc::new(MemoryRepository::new(state));
		let runtime = Arc::new(Environment {
			connection,
			..Default::default()
		});
		let storage = Arc::new(Storage::default());
		let (drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage.clone(),
				Arc::new(crate::NoopExecutionPods),
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: steps.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		Self {
			repo,
			runtime,
			storage,
			space,
			worker,
			drain,
		}
	}

	async fn run(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<Option<RunPhase>> {
		let (_stop, rx) = watch::channel(None);
		// Only a Worker that hangs takes this long. Hundreds of turns need more than 5 s on a
		// busy host with coverage.
		tokio::time::timeout(
			Duration::from_secs(60),
			self.worker.execute(outside, space, rx),
		)
		.await
		.expect("Worker should release its Slot")
	}

	fn ledger(&self) -> CheckpointLedger {
		let state = self.repo.snapshot();
		let task = &state.tasks[&self.space.task_id];
		task.scratch_ledger(self.space.run_id).unwrap()
	}

	/// The step that the committed copy of the Scratch Space goes through, and the last one the Run
	/// took. A Worker Pod that never held the files detects a gap when they differ.
	fn saved_and_last_step(&self) -> (u64, u64) {
		let state = self.repo.snapshot();
		let task = &state.tasks[&self.space.task_id];
		let copy = task.runs[&self.space.run_id].scratch_checkpoint_id;
		let saved = copy.map_or(0, |id| self.storage.saved.lock().unwrap()[&id]);
		let kept: Option<Progress> = task
			.kept(
				self.space.run_id,
				aidash_application::coordination::CONVERSATION,
			)
			.unwrap();
		(saved, kept.unwrap_or_default().steps)
	}
}
fn call(name: &str, args: Value) -> ToolCall {
	ToolCall {
		id: Uuid::new_v4().to_string(),
		name: name.into(),
		arguments: args,
	}
}

#[tokio::test]
async fn a_judge_can_investigate_but_cannot_replace_and_delivery_retries_the_same_answer() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let submit = call(
			"candidate_submit",
			json!({"goal_revision":1,"answer_text":"Page 3 is missing."}),
		);
		let model = &fx.runtime.model;
		model.reply(vec![submit.clone(), call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let snapshot = fx.repo.snapshot();
		let task = &snapshot.tasks[&fx.space.task_id];
		let judge = task
			.runs
			.values()
			.find(|run| run.role_kind == RunKind::GoalJudge)
			.unwrap();
		let judge_space = ScratchSpace {
			run_id: judge.id,
			..fx.space
		};
		model.refresh.store(true, Ordering::SeqCst);
		model.reply(
			vec![submit, call("file_read", json!({"path":"source"}))],
			"",
		);
		model.reply(
			vec![],
			r#"{"verdict":"accepted","reason":"Only page 3 is missing."}"#,
		);
		assert_eq!(
			fx.run(outside, judge_space).await.unwrap(),
			Some(RunPhase::Completed)
		);
		let final_state = fx.repo.snapshot();
		let task = &final_state.tasks[&fx.space.task_id];
		assert_eq!(task.task.status, TaskStatus::Completed);
		assert_eq!(task.task.started_judgment_attempts, 1);
		assert_eq!(task.judgments[0].dispatches, 3);
		assert_eq!(task.candidates.len(), 1);
		let spent = final_state.task_spending(task.task.id);
		assert_eq!((spent.spent_nanocredits, spent.unknown_cost_calls), (21, 0));
		{
			let calls = fx.runtime.invoked.lock().unwrap();
			assert_eq!(calls.len(), 1);
			assert_eq!(calls[0].call.name, "file_read");
			assert_eq!(
				calls[0].investigating.as_ref().unwrap().id,
				task.candidates[0].id
			);
			let prompts = model.prompts.lock().unwrap();
			assert!(
				prompts[1]
					.tools
					.iter()
					.all(|t| t.name != "candidate_submit" && t.name != "notify")
			);
			assert!(
				prompts[2]
					.input_body()
					.to_string()
					.contains("tool_not_for_this_run")
			);
		}
		let sink = Delivery(Mutex::new(vec![]));
		let send = async |outside: &mut OutsideTx| {
			terminal::deliver(
				outside,
				&*fx.repo,
				&*fx.storage,
				&sink,
				fx.space.workspace_id,
				fx.space.task_id,
			)
			.await
		};
		assert!(send(outside).await.is_err());
		assert!(send(outside).await.unwrap());
		assert!(!send(outside).await.unwrap());
		let attempts = sink.0.lock().unwrap();
		assert_eq!(attempts.len(), 2);
		assert_eq!(attempts[0], attempts[1]);
		assert_eq!(
			attempts[1].deliverable.as_ref().unwrap().answer_text,
			"Page 3 is missing."
		);
	})
	.await
}

#[tokio::test]
async fn resume_mounts_only_its_newest_intact_copy_and_reports_a_gap_outside_the_tool_receipt() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(8);
		fx.storage.unchanged_through.store(1, Ordering::SeqCst);
		let model = &fx.runtime.model;
		model.reply(
			vec![call("human_request", json!({"question":"Which edition?"}))],
			"",
		);
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForHuman)
		);
		assert!(fx.storage.purged.lock().unwrap().is_empty());
		let ledger = fx.ledger();
		let [damaged, own] = ledger.records() else {
			panic!("two checkpoints with distinct contents")
		};
		assert_eq!((damaged.through_step, own.through_step), (2, 1));
		assert_eq!(damaged.purpose, CheckpointPurpose::Release);
		fx.storage.damaged.lock().unwrap().insert(damaged.id);
		fx.storage.is_gone.store(true, Ordering::SeqCst);
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.answer_run(
					fx.space.task_id,
					fx.space.run_id,
					state.tenant.owner_identity_id,
					json!("second edition"),
					now,
				)?;
				state.create_note(
					Principal::Person(state.tenant.owner_identity_id),
					NoteContent {
						title: "OCR hint".into(),
						body: "Blueberry procedure".into(),
						tags: Default::default(),
					},
					None,
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();
		model.reply(vec![call("memory_lookup", json!({"query":"OCR"}))], "");
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		assert_eq!(*fx.storage.mounted.lock().unwrap(), vec![Some(own.id)]);
		assert!(fx.storage.purged.lock().unwrap().contains(&fx.space));
		let prompts = model.prompts.lock().unwrap();
		let ModelContext::Native(native) = &prompts[1].context else {
			panic!("expected Native request")
		};
		let NativeMessage::Tool { envelope, .. } = &native.history[1] else {
			panic!("expected a tool receipt")
		};
		assert_eq!(envelope.source, Source::Tool);
		assert_eq!(envelope.content["status"], "waiting");
		assert!(native.history.iter().any(|m| {
			let NativeMessage::Data { envelope, .. } = m else {
				return false;
			};
			envelope.source == Source::PodNotice
				&& envelope.content["scratch_gap_detected"] == true
				&& envelope.content["scratch_recovery"]
					.as_str()
					.is_some_and(|words| words.contains("failed verification"))
		}));
		let resumed = prompts[1].input_body().to_string();
		assert!(resumed.contains("second edition"));
		assert!(!resumed.contains("Blueberry procedure"));
		assert!(
			prompts[2]
				.input_body()
				.to_string()
				.contains("Blueberry procedure")
		);
		let context = &fx.repo.snapshot().tasks[&fx.space.task_id].contexts[&fx.space.run_id];
		assert!(!context.to_string().contains("Blueberry procedure"));
	})
	.await
}

#[tokio::test]
async fn loss_between_invoke_and_receipt_reconciles_the_original_call_without_sending_it_again() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(5);
		let model = &fx.runtime.model;
		model.reply(vec![call("notify", json!({"item":"receipt"}))], "");
		assert!(matches!(
			fx.run(outside, fx.space).await,
			Err(Error::Unavailable(_))
		));
		fx.repo.set_time(Utc::now() + chrono::Duration::minutes(1));
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		let first = fx.runtime.invoked.lock().unwrap();
		let recovered = fx.runtime.reconciled.lock().unwrap();
		assert_eq!(first.len(), 1);
		assert_eq!(recovered.len(), 1);
		assert_eq!(first[0].id, recovered[0].id);
		assert!(first[0].authority.generation < recovered[0].authority.generation);
		assert_eq!(model.prompts.lock().unwrap().len(), 1);
	})
	.await
}

/// Leave the open call as a Worker of a former version did, which wrote nothing beside it.
async fn as_opened_by_a_former_version(
	fx: &Fixture,
	outside: &mut OutsideTx,
	change: impl FnOnce(&mut Value) + Send,
) {
	let ScratchSpace {
		workspace_id,
		task_id,
		run_id,
	} = fx.space;
	let first = fx.runtime.invoked.lock().unwrap()[0].clone();
	fx.repo
		.transact(outside, workspace_id, |state, _| {
			let kept = aidash_application::coordination::CONVERSATION;
			let task = state.task_mut(task_id)?;
			let mut progress: Value = task.kept(run_id, kept)?.unwrap();
			let context = task.contexts.get_mut(&run_id).unwrap();
			let more = context.as_object_mut().unwrap().remove("harness_more");
			let tracked = json!([first.id, first.authority.generation]);
			assert_eq!(more.unwrap()["tracked"], tracked);
			change(&mut progress);
			task.keep(run_id, kept, &progress)
		})
		.await
		.unwrap();
}

/// Regression: a call that a former version had opened looked like one of this version. So a missing
/// note of its command read as if the command had never been sent, and it ran a second time.
#[rstest::rstest]
#[case::by_this_version(false)]
#[case::by_a_former_version(true)]
#[tokio::test]
async fn a_recovered_call_tells_which_version_opened_it(#[case] is_former: bool) {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(5);
		fx.runtime
			.model
			.reply(vec![call("notify", json!({"item":"receipt"}))], "");
		assert!(fx.run(outside, fx.space).await.is_err());
		if is_former {
			as_opened_by_a_former_version(&fx, outside, |_| ()).await;
		}
		fx.repo.set_time(Utc::now() + chrono::Duration::minutes(1));
		fx.run(outside, fx.space).await.unwrap();

		let first = &fx.runtime.invoked.lock().unwrap()[0];
		let recovered = fx.runtime.reconciled.lock().unwrap();
		assert_eq!(recovered.len(), 1);
		assert_eq!(recovered[0].id, first.id);
		assert_eq!(first.started_in, Some(first.authority.generation));
		let expected = (!is_former).then_some(first.authority.generation);
		assert_eq!(recovered[0].started_in, expected);
	})
	.await
}

/// Regression: a former version changed the shared state in a transaction of its own. If its Worker
/// ended before the receipt, the next one made the same change again.
#[rstest::rstest]
#[case("goal_propose", json!({"proposed_text":"Read both editions","reason":"They differ"}))]
#[case("connection_request", json!({
	"name":"mail", "destinations":["example.org"], "operations":["read"], "reason":"Replies"
}))]
#[case("duty_create", json!({"definition":duty("Inbox")}))]
#[case("duty_update", json!({"duty_id":Uuid::nil(), "definition":duty("Inbox")}))]
#[tokio::test]
async fn a_change_that_a_former_version_left_open_is_not_made_again(
	#[case] tool: &str,
	#[case] arguments: Value,
) {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(5);
		let model = &fx.runtime.model;
		model.reply(vec![call("notify", json!({}))], "");
		assert!(fx.run(outside, fx.space).await.is_err());
		as_opened_by_a_former_version(&fx, outside, |progress| {
			progress["calls"][0]["name"] = json!(tool);
			progress["calls"][0]["arguments"] = arguments;
		})
		.await;
		fx.repo.set_time(Utc::now() + chrono::Duration::minutes(1));
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);

		assert!(fx.runtime.reconciled.lock().unwrap().is_empty());
		let state = fx.repo.snapshot();
		let task = &state.tasks[&fx.space.task_id];
		assert!(state.duties.duties.is_empty());
		assert!(task.messages.is_empty());
		let told: Vec<_> = task
			.activities
			.iter()
			.filter(|row| row.label == tool)
			.map(|row| row.status.as_deref())
			.collect();
		assert_eq!(told, [Some("uncertain")]);
	})
	.await
}

#[tokio::test]
async fn an_interrupt_cuts_an_inflight_dispatch_and_keeps_its_original_reservation() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(2);
		let (stop, rx) = watch::channel(None);
		let run = fx.worker.execute(outside, fx.space, rx);
		let interrupt = async {
			fx.runtime.model.started.notified().await;
			stop.send_replace(Some(Interrupt::AccessLost));
		};
		let (phase, ()) = tokio::time::timeout(Duration::from_secs(5), async {
			tokio::join!(run, interrupt)
		})
		.await
		.unwrap();
		assert_eq!(phase.unwrap(), Some(RunPhase::Stopped));
		let snapshot = fx.repo.snapshot();
		let reservation = snapshot.reservations.values().next().unwrap();
		assert_eq!(reservation.charge(), Charge::Pending);
		assert_eq!(reservation.run_id, fx.space.run_id);
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				assert!(state.settle(reservation.attempt_id, Some(4), now)?);
				assert!(!state.settle(reservation.attempt_id, Some(4), now)?);
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(
			fx.repo.snapshot().reservations[&reservation.attempt_id].charge(),
			Charge::Known { nanocredits: 4 }
		);
	})
	.await
}

#[tokio::test]
async fn a_quantum_checkpoints_the_reply_and_drain_blocks_new_leases() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(1);
		fx.runtime.model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		let before = fx.repo.snapshot().tasks[&fx.space.task_id].runs[&fx.space.run_id].clone();
		assert!(before.scratch_checkpoint_id.is_some());
		fx.drain.send_replace(true);
		assert_eq!(fx.run(outside, fx.space).await.unwrap(), None);
		assert_eq!(
			before,
			fx.repo.snapshot().tasks[&fx.space.task_id].runs[&fx.space.run_id]
		);
		fx.drain.send_replace(false);
		let (auth, phase) = fx
			.worker
			.execute_task_next_with_news(
				outside,
				fx.space.workspace_id,
				fx.space.task_id,
				watch::channel(None).1,
				watch::channel(0).1,
			)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(auth.run_id, fx.space.run_id);
		assert_eq!(phase, RunPhase::Retired);
		assert_eq!(fx.runtime.model.prompts.lock().unwrap().len(), 1);
	})
	.await
}

#[tokio::test]
async fn a_preexisting_stop_prevents_the_first_dispatch() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(1);
		let (_stop, rx) = watch::channel(Some(Interrupt::Stopped));
		assert_eq!(
			fx.worker.execute(outside, fx.space, rx).await.unwrap(),
			Some(RunPhase::Stopped)
		);
		assert!(fx.repo.snapshot().reservations.is_empty());
		assert!(fx.runtime.model.prompts.lock().unwrap().is_empty());
		assert_eq!(*fx.storage.purged.lock().unwrap(), [fx.space]);
	})
	.await
}

/// Regression: the Run waited for a receipt that no provider ever sends.
#[tokio::test]
async fn a_dropped_model_stream_is_asked_again_and_its_reservation_settles_late() {
	use aidash_application::{coordination::worker_demand, ports::WorkerScan};
	use aidash_domain::scaling::SlotFacts;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(4);
		let model = &fx.runtime.model;
		model
			.replies
			.lock()
			.unwrap()
			.push_back(Err(Error::InferenceStalled));
		let begun = fx.repo.snapshot().workspace.created_at;
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		let pending = fx.repo.snapshot();
		let lost = pending.reservations.values().next().unwrap();
		assert_eq!(lost.state, ReservationState::Unknown);
		assert_eq!(model.prompts.lock().unwrap().len(), 1);
		let demand = async |outside: &mut OutsideTx, after: i64| {
			fx.repo.set_time(begun + chrono::Duration::seconds(after));
			let slots = SlotFacts {
				effective_ready: 0,
				most: 2,
			};
			worker_demand(fx.repo.demand(outside).await.unwrap(), slots).released_waits
		};
		assert_eq!(demand(outside, 29).await, 0);
		assert_eq!(demand(outside, 30).await, 1);
		model.reply(vec![call("retire", json!({}))], "");
		let (_stop, rx) = watch::channel(None);
		let (auth, phase) = fx
			.worker
			.execute_next(outside, fx.space.workspace_id, rx)
			.await
			.unwrap()
			.expect("the Run is due");
		assert_eq!((auth.run_id, phase), (fx.space.run_id, RunPhase::Retired));
		settles_late(&fx, outside, lost.attempt_id).await;
	})
	.await
}

/// The provider answered and charged, so asking the same again would only pay twice.
#[tokio::test]
async fn a_paid_answer_that_cannot_be_used_is_not_bought_again() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(4);
		let model = &fx.runtime.model;
		model.reply(vec![], "cut off");
		{
			let mut replies = model.replies.lock().unwrap();
			let paid = replies.pop_front().unwrap().unwrap();
			let failure = aidash_domain::context::recovery::Failure::Refused;
			replies.push_back(Err(Error::TerminalResponse(failure, Box::new(paid))));
		}
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Failed)
		);
		let state = fx.repo.snapshot();
		assert_eq!(state.reservations.len(), 1);
		let paid = state.reservations.values().next().unwrap();
		assert_eq!(paid.charge(), Charge::Known { nanocredits: 7 });
		assert_eq!(model.prompts.lock().unwrap().len(), 1);
	})
	.await
}

/// A receipt without a cost still says that the provider answered, so the Run must not ask again.
#[tokio::test]
async fn an_answer_of_unknown_cost_that_cannot_be_used_is_not_bought_again() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::metered(4);
		let model = &fx.runtime.model;
		let failure = aidash_domain::context::recovery::Failure::Refused;
		let answered = ModelResponse {
			usage_complete: true,
			..Default::default()
		};
		assert_eq!(answered.reported.cost, None);
		model
			.replies
			.lock()
			.unwrap()
			.push_back(Err(Error::TerminalResponse(failure, Box::new(answered))));
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Failed)
		);
		let state = fx.repo.snapshot();
		assert_eq!(state.reservations.len(), 1);
		let attempt = state.reservations.values().next().unwrap();
		assert_eq!(attempt.state, ReservationState::Completed);
		assert_eq!(attempt.charge(), Charge::Unknown);
		assert_eq!(model.prompts.lock().unwrap().len(), 1);
	})
	.await
}

/// Regression: a Worker that took over found the call of a dead one and waited for it forever.
#[tokio::test]
async fn a_takeover_asks_again_after_a_model_call_that_died_with_its_worker() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(4);
		let model = &fx.runtime.model;
		let run = fx.repo.snapshot().tasks[&fx.space.task_id].runs[&fx.space.run_id].clone();
		let lost = AttemptId::from(Uuid::new_v4());
		let binding = fx.runtime.bind(outside, &run, lost).await.unwrap();
		let dead = fx
			.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				let auth = state.acquire(
					fx.space.task_id,
					fx.space.run_id,
					"dead",
					chrono::Duration::seconds(30),
					now,
				)?;
				Progress::prepare(state, auth, &binding, lost, now)?;
				Ok(auth)
			})
			.await
			.unwrap();
		assert_eq!(
			fx.repo.snapshot().reservations[&lost].state,
			ReservationState::Dispatched
		);
		fx.repo.set_time(Utc::now() + chrono::Duration::minutes(1));
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let state = fx.repo.snapshot();
		assert_eq!(state.reservations[&lost].state, ReservationState::Unknown);
		assert!(
			state
				.reservations
				.values()
				.any(|r| r.execution_generation > dead.generation)
		);
		let ends: Vec<_> = state.tasks[&fx.space.task_id]
			.activities
			.iter()
			.filter(|row| {
				row.activity_kind == aidash_domain::run_activity::RunActivityKind::DispatchFinished
			})
			.map(|row| (row.payload["attempt_id"].clone(), row.status.as_deref()))
			.collect();
		assert_eq!(ends.len(), 2, "each call ends once");
		assert_eq!(ends[0], (json!(lost), Some("unknown")));
		assert_eq!(ends[1].1, Some("completed"));
		{
			let prompts = model.prompts.lock().unwrap();
			assert_eq!(prompts.len(), 1);
			let ModelContext::Native(context) = &prompts[0].context else {
				panic!("unexpected harness")
			};
			let history = serde_json::to_string(&context.history).unwrap();
			assert!(history.contains("inference_settled_without_response"));
			assert!(history.contains(&lost.to_string()));
		}
		settles_late(&fx, outside, lost).await;
	})
	.await
}

/// A receipt for the lost call counts once beside the call that replaced it.
async fn settles_late(fx: &Fixture, outside: &mut OutsideTx, lost: AttemptId) {
	let open = fx.repo.snapshot().reservations[&lost].clone();
	assert_eq!(
		(open.state, open.settled_at),
		(ReservationState::Unknown, None)
	);
	fx.repo
		.transact(outside, fx.space.workspace_id, move |state, now| {
			assert!(state.settle(lost, Some(4), now)?);
			assert!(!state.settle(lost, Some(4), now)?);
			assert!(!state.release_unsent(lost, now)?);
			Ok(())
		})
		.await
		.unwrap();
	let state = fx.repo.snapshot();
	let task = &state.tasks[&fx.space.task_id];
	assert_eq!(state.task_spending(task.task.id).spent_nanocredits, 11);
	assert_eq!(state.reservations.len(), 2);
	assert!(
		state
			.reservations
			.values()
			.all(|r| r.run_id == fx.space.run_id && r.state == ReservationState::Completed)
	);
	assert_eq!(task.runs[&fx.space.run_id].phase, RunPhase::Retired);
}

#[tokio::test]
async fn dreaming_learns_from_a_closed_task_and_charges_only_the_workspace() {
	use aidash_application::memory::Dreaming;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(4);
		let id = fx.space.task_id;
		let run_id = fx
			.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.workspace.dreaming_enabled = true;
				state.stop_task(id, state.tenant.owner_identity_id, now)?;
				let Dreaming::Started(run) = state.start_dreaming(id, now)? else {
					panic!("learning not scheduled")
				};
				Ok(run)
			})
			.await
			.unwrap();
		let model = &fx.runtime.model;
		let facts = json!({"facts":[{
			"title":"Review","text":"Find missing pages.",
			"kind":"world","learning":"fact","source":0
		}]});
		model.reply(vec![], &facts.to_string());
		assert_eq!(
			fx.run(outside, ScratchSpace { run_id, ..fx.space })
				.await
				.unwrap(),
			Some(RunPhase::Completed)
		);
		let snapshot = fx.repo.snapshot();
		let task = &snapshot.tasks[&id].task;
		assert_eq!(task.status, TaskStatus::Stopped);
		assert_eq!(snapshot.memory.len(), 1);
		assert_eq!(snapshot.task_spending(task.id).spent_nanocredits, 0);
		assert_eq!(
			snapshot
				.spending(snapshot.workspace.created_at)
				.spent_nanocredits,
			7
		);
		let prompts = model.prompts.lock().unwrap();
		assert!(prompts[0].tools.is_empty());
		assert!(prompts[0].response_format.is_some());
	})
	.await
}

#[tokio::test]
async fn stale_replacement_names_the_candidate_and_a_limit_pauses_without_losing_the_answer() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(2);
		let id = fx.space.task_id;
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, _| {
				state.task_mut(id)?.task.max_judgment_attempts = 1;
				Ok(())
			})
			.await
			.unwrap();
		let submit = |answer: &str, replaces: Option<Uuid>| {
			call(
				"candidate_submit",
				json!({
					"answer_text":answer,"goal_revision":1,"expected_active_candidate_id":replaces
				}),
			)
		};
		let model = &fx.runtime.model;
		model.reply(
			vec![
				submit("First", None),
				submit("Second", Some(Uuid::new_v4())),
			],
			"",
		);
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		let first = fx.repo.snapshot().tasks[&id].candidates[0].id;
		model.reply(vec![submit("Replacement", Some(first.get()))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		{
			let prompts = model.prompts.lock().unwrap();
			let ModelContext::Native(context) = &prompts[1].context else {
				panic!()
			};
			let envelope = context
				.history
				.iter()
				.rev()
				.find_map(|m| match m {
					NativeMessage::Tool { envelope, .. } => Some(envelope),
					_ => None,
				})
				.unwrap();
			assert_eq!(envelope.content["status"], "rejected");
			assert_eq!(envelope.content["current_candidate_id"], json!(first));
			assert_eq!(envelope.content["goal_revision"], 1);
		}
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		let snapshot = fx.repo.snapshot();
		let task = &snapshot.tasks[&id];
		assert_eq!(task.task.status, TaskStatus::WaitingForHuman);
		assert_eq!(task.candidates.len(), 2);
		assert_eq!(task.candidates[1].answer_text, "Replacement");
		assert_eq!(task.task.started_judgment_attempts, 1);
	})
	.await
}

#[tokio::test]
async fn a_specialist_joins_once_and_a_bad_lookup_does_not_replay_the_claim() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(9);
		let model = &fx.runtime.model;
		let agent = json!({"agent_id":"page-reader","agent_version":"1.0.0"});
		let helper = |need: &str| call("help_request", json!({"agent":agent,"need":need}));
		model.reply(
			vec![
				call(
					"specialist_create",
					json!({
						"agent":agent,"name":"Page reader","instructions":"Compare pages.","uses":{}
					}),
				),
				helper("Find omissions"),
				helper("  FIND omissions  "),
				call(
					"work_claim",
					json!({
						"resource_kind":"page","resource_key":"3","input_version":"edition-2","case_key":"edition:2"
					}),
				),
				call("memory_lookup", json!({"limit":0})),
			],
			"",
		);
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let snapshot = fx.repo.snapshot();
		let task = &snapshot.tasks[&fx.space.task_id];
		assert_eq!(task.runs.len(), 2);
		assert_eq!(task.specialists.len(), 1);
		assert_eq!(task.help.len(), 1);
		let peer = task.help[0].admitted_run_id.unwrap();
		assert!(task.runs[&peer].is_task_local_specialist);
		assert_eq!(task.claims.len(), 1);
		assert_eq!(task.discovery.claim_cases[&task.claims[0].id], "edition:2");
		assert_eq!(task.claims[0].holder_run_id, fx.space.run_id);
		assert!(task.claims[0].released_at.is_some());
		let prompts = model.prompts.lock().unwrap();
		assert!(
			prompts[1]
				.input_body()
				.to_string()
				.contains("arguments_not_decoded")
		);
		assert!(fx.runtime.invoked.lock().unwrap().is_empty());
	})
	.await
}

/// Regression: a refused call parked its Run under a key that nothing ever resolved.
#[tokio::test]
async fn a_throttled_model_call_wakes_and_resumes_after_retry_deadline() {
	use aidash_application::{
		coordination::worker_demand, ports::WorkerScan, recovery::ProviderThrottle,
	};
	use aidash_domain::scaling::SlotFacts;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(3);
		let model = &fx.runtime.model;
		let throttle = ProviderThrottle {
			status: 429,
			retry_after: Some(Duration::from_secs(20)),
			reason: "busy".into(),
		};
		model
			.replies
			.lock()
			.unwrap()
			.push_back(Err(Error::Port(Box::new(throttle))));
		let begun = fx.repo.snapshot().workspace.created_at;
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		let demand = async |outside: &mut OutsideTx, after: i64| {
			fx.repo.set_time(begun + chrono::Duration::seconds(after));
			let slots = SlotFacts {
				effective_ready: 0,
				most: 2,
			};
			worker_demand(fx.repo.demand(outside).await.unwrap(), slots).released_waits
		};
		assert_eq!(demand(outside, 19).await, 0);
		assert_eq!(demand(outside, 20).await, 1);
		model.reply(vec![], "Done");
		let (_stop, rx) = watch::channel(None);
		let (auth, phase) = fx
			.worker
			.execute_next(outside, fx.space.workspace_id, rx)
			.await
			.unwrap()
			.expect("the Run is due");
		assert_eq!((auth.run_id, phase), (fx.space.run_id, RunPhase::Retired));
		let state = fx.repo.snapshot();
		let spent = state.spending(begun);
		assert_eq!((spent.spent_nanocredits, spent.unknown_cost_calls), (7, 0));
	})
	.await
}

/// Regression: a Run without a Model asked for one again and again, or never.
#[tokio::test]
async fn an_unbound_model_wait_stays_idle_until_a_model_is_enabled() {
	use aidash_application::{
		coordination::worker_demand, ports::WorkerScan, tenants::change_tenant,
	};
	use aidash_domain::scaling::SlotFacts;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(3);
		let before = fx.repo.snapshot();
		let (tenant, begun) = (before.tenant.id, before.workspace.created_at);
		let enable = async |outside: &mut OutsideTx, is_enabled: bool| {
			change_tenant(outside, &*fx.repo, tenant, move |state, _| {
				for model in state.registry.models.values_mut() {
					model.enabled = is_enabled;
				}
				Ok(())
			})
			.await
			.unwrap()
		};
		let demand = async |outside: &mut OutsideTx| {
			let slots = SlotFacts {
				effective_ready: 0,
				most: 2,
			};
			worker_demand(fx.repo.demand(outside).await.unwrap(), slots).released_waits
		};
		enable(outside, false).await;
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		fx.repo.set_time(begun + chrono::Duration::days(1));
		assert_eq!(demand(outside).await, 0);
		assert!(fx.run(outside, fx.space).await.is_err());
		enable(outside, true).await;
		assert_eq!(demand(outside).await, 1);
		fx.runtime.model.reply(vec![], "Done");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
	})
	.await
}

#[tokio::test]
async fn aidashs_own_loop_records_the_same_kinds_of_steps_as_an_external_agent() {
	use aidash_domain::run_activity::RunActivityKind as Kind;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(5);
		let model = &fx.runtime.model;
		let task = fx.space.task_id;
		fx.repo
			.transact(outside, fx.space.workspace_id, move |state, now| {
				let owner = state.tenant.owner_identity_id;
				let question = aidash_domain::message::NewMessage {
					recipient_run_ids: vec![fx.space.run_id],
					priority: Default::default(),
					reason: None,
					task_seq: 0,
					id: Uuid::new_v4().into(),
					reply_to: None,
					board_kind: Some(aidash_domain::message::BoardEntryKind::Question),
					body: "Which edition?".into(),
					artifact_refs: Vec::new(),
				};
				state.post_person(owner, task, question, now)?;
				Ok(())
			})
			.await
			.unwrap();
		model.reply(
			vec![
				call("file_read", json!({"file_id":"f1","version":2})),
				call("memory_lookup", json!({"query":"OCR"})),
				call("retire", json!({})),
			],
			"",
		);
		fx.run(outside, fx.space).await.unwrap();
		let snapshot = fx.repo.snapshot();
		let rows = &snapshot.tasks[&task].activities;
		let shown: Vec<_> = rows
			.iter()
			.map(|row| (row.activity_kind, row.label.as_str(), row.source_bytes_read))
			.collect();
		assert_eq!(
			shown,
			[
				(Kind::NoticeDelivered, "question", 0),
				(Kind::DispatchStarted, "reader", 0),
				(Kind::DispatchFinished, "reader", 0),
				(Kind::Environment, "Checkpoint saved (step, 1 bytes)", 0),
				(Kind::SourceRead, "file_read", 42),
				(Kind::ToolCall, "memory_lookup", 0),
				(Kind::CoordinationCall, "retire", 0),
			]
		);
		assert_eq!(rows[2].cost_nanocredits, Some(7));
		assert_eq!(rows[4].payload["file_id"], "f1");
	})
	.await
}

/// Regression: peers saw only opaque ids and could not tell whom to invite.
#[test]
fn agent_discover_tells_peers_what_each_agent_is_and_runs_on() {
	use aidash_application::registry::AgentDraft;
	use aidash_domain::{
		AgentEngine,
		external_agent::Harness,
		task::{AgentRef, specialist::NewSpecialist},
		tool::BuiltinTool,
	};

	let now = Utc::now();
	let (mut state, leased) = participants(1, now);
	let auth = leased[0];
	let (connection, _) = connect_model(&mut state, now);
	let owner = state.tenant.owner_identity_id;
	let mut expected = Vec::new();
	let mut pins = Vec::new();
	let mut engines = Vec::new();
	for (model, name, description) in [
		("gpt-6.3-astra", "Planner", "Splits a Goal into work."),
		("gpt-6.1-terra", "Builder", "Writes the code."),
		("gpt-6-luna", "Reader", "Reads long documents."),
	] {
		let (pin, engine) = in_tenant(&mut state, now, |tenant| {
			let paid = tenant
				.registry
				.models
				.values()
				.find(|model| model.connection_id == Some(connection))
				.unwrap();
			let definition = paid.definition.clone();
			let model =
				tenant.register_model(owner, model.into(), definition, Some(connection), now)?;
			let engine = AgentEngine::InternalModel { model_id: model.id };
			let draft = AgentDraft {
				base_image: None,
				name: name.into(),
				description: description.into(),
				instructions: "Work with your peers.".into(),
				engine: engine.clone(),
				skill_ids: Vec::new(),
				plugin_ids: Vec::new(),
				removed_default_tools: Default::default(),
			};
			Ok((tenant.save_agent(owner, draft, now)?, engine))
		})
		.unwrap();
		expected.push(json!({
			"agent_id": pin.agent_id,
			"agent_version": pin.agent_version,
			"name": name,
			"description": description,
			"engine": engine,
			"model": model,
			"uses": {"skills": [], "plugins": [], "connections": [connection]},
		}));
		pins.push(pin);
		engines.push(engine);
	}
	// An Agent that left the Registry stays pinned to the Task.
	pins.push(AgentRef {
		agent_id: "gone".into(),
		agent_version: "1".into(),
	});
	expected.push(json!({"agent_id": "gone", "agent_version": "1"}));

	let external = AgentEngine::ExternalAcp {
		harness: Harness::Codex,
		model: Some("gpt-6.2-sol".into()),
		connection_id: None,
	};
	let task = state.task_mut(auth.task_id).unwrap();
	task.agents = pins;
	task.available
		.engines
		.extend([engines[2].clone(), external.clone()]);
	let mut specialists = Vec::new();
	for (id, engine, model) in [
		("coder", external, "gpt-6.2-sol"),
		("page-reader", engines[2].clone(), "gpt-6-luna"),
	] {
		let agent = AgentRef {
			agent_id: id.into(),
			agent_version: "1.0.0".into(),
		};
		specialists.push(json!({
			"agent_id": id,
			"agent_version": "1.0.0",
			"name": format!("The {id}"),
			"engine": engine,
			"model": model,
			"uses": {"skills": [], "plugins": [], "connections": []},
		}));
		let new = NewSpecialist {
			agent,
			name: format!("The {id}"),
			instructions: "Compare pages.".into(),
			engine,
			uses: Default::default(),
		};
		// A peer cannot borrow another Agent's engine to create a specialist.
		assert!(state.create_specialist(auth, new.clone(), now).is_err());
		let task = state.task_mut(auth.task_id).unwrap();
		let specialist = aidash_domain::task::specialist::Specialist::create(
			&task.task,
			&task.runs[&auth.run_id],
			&auth,
			&task.available,
			new,
			now,
		)
		.unwrap();
		task.specialists
			.insert(specialist.agent.clone(), specialist);
	}

	let effect = coordination::carry_out(
		&mut state,
		auth,
		BuiltinTool::AgentDiscover,
		&json!({}),
		1,
		now,
	);
	let Ok(Some(coordination::Effect::Done(found))) = effect else {
		panic!("agent_discover answers at once");
	};
	assert_eq!(
		found,
		json!({"agents": expected, "specialists": specialists})
	);
}

/// Regression: only the end of a quantum saved the Scratch Space, so the files of a Run that waited
/// were gone when another Worker Pod went on with it.
#[tokio::test]
async fn a_run_that_waits_for_its_model_leaves_a_copy_of_every_step() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let model = &fx.runtime.model;
		model.reply(vec![call("file_read", json!({"path":"source"}))], "");
		let dropped = Err(Error::InferenceStalled);
		model.replies.lock().unwrap().push_back(dropped);
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert_eq!(fx.saved_and_last_step(), (2, 2));
	})
	.await
}

#[tokio::test]
async fn a_run_whose_model_is_turned_off_leaves_a_copy_of_every_step() {
	use aidash_application::tenants::change_tenant;
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(1);
		let model = &fx.runtime.model;
		model.reply(vec![call("file_read", json!({"path":"source"}))], "");
		for _ in 0..2 {
			assert_eq!(
				fx.run(outside, fx.space).await.unwrap(),
				Some(RunPhase::Ready)
			);
		}
		let tenant = fx.repo.snapshot().tenant.id;
		change_tenant(outside, &*fx.repo, tenant, |state, _| {
			for model in state.registry.models.values_mut() {
				model.enabled = false;
			}
			Ok(())
		})
		.await
		.unwrap();
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert_eq!(fx.saved_and_last_step(), (2, 2));
	})
	.await
}

#[rstest::rstest]
#[case::for_a_person("human_request", json!({"question":"Which edition?"}), RunPhase::WaitingForHuman)]
#[case::for_a_tool("slow_tool", json!({}), RunPhase::WaitingForOperation)]
#[case::for_a_peer("peer_wait", json!({"any_of":[{"kind":"elapsed","seconds":60}]}), RunPhase::WaitingForOperation)]
#[tokio::test]
async fn a_tool_that_makes_the_run_wait_saves_the_step_it_ends(
	#[case] tool: &str,
	#[case] arguments: Value,
	#[case] waits: RunPhase,
) {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let calls = vec![
			call("file_read", json!({"path":"source"})),
			call(tool, arguments),
		];
		fx.runtime.model.reply(calls, "");
		assert_eq!(fx.run(outside, fx.space).await.unwrap(), Some(waits));
		assert_eq!(fx.saved_and_last_step(), (3, 3));
	})
	.await
}

/// A submission that a person has to judge ends the lease in the middle of the quantum.
#[tokio::test]
async fn a_submission_that_pauses_the_task_saves_the_step_it_ends() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let id = fx.space.task_id;
		fx.repo
			.transact(outside, fx.space.workspace_id, move |state, _| {
				let task = &mut state.task_mut(id)?.task;
				task.max_judgment_attempts = 0;
				Ok(())
			})
			.await
			.unwrap();
		let submit = json!({"goal_revision":1,"answer_text":"Page 3 is missing."});
		fx.runtime
			.model
			.reply(vec![call("candidate_submit", submit)], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		let state = fx.repo.snapshot();
		assert_eq!(state.tasks[&id].task.status, TaskStatus::WaitingForHuman);
		assert_eq!(fx.saved_and_last_step(), (2, 2));
	})
	.await
}

/// Nobody gets to save anything once the Worker Pod is killed.
#[tokio::test]
async fn a_worker_that_dies_during_a_tool_leaves_a_copy_of_every_finished_step() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		let calls = vec![
			call("file_read", json!({"path":"source"})),
			call("notify", json!({"item":"receipt"})),
		];
		fx.runtime.model.reply(calls, "");
		assert!(fx.run(outside, fx.space).await.is_err());
		assert_eq!(fx.saved_and_last_step(), (2, 2));
	})
	.await
}

/// What a tool did is known only from its receipt, so a blob store that is down cannot hold it up.
#[tokio::test]
async fn a_receipt_is_kept_and_the_run_waits_even_if_its_files_cannot_be_saved() {
	OutsideTx::test_root(async |outside| {
		let mut fx = Fixture::new(10);
		fx.worker = Arc::new(
			Arc::try_unwrap(fx.worker)
				.ok()
				.unwrap()
				.with_checkpoint_retry(Duration::from_secs(2)),
		);
		fx.storage.is_broken.store(true, Ordering::SeqCst);
		fx.runtime
			.model
			.reply(vec![call("slow_tool", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert_eq!(fx.saved_and_last_step(), (0, 2));
		assert!(fx.storage.failed_copies.load(Ordering::SeqCst) >= 2);
		let ledger = fx.ledger();
		let failure = ledger.failure().expect("unsaved files are recorded");
		assert_eq!(failure.kind, SaveFailureKind::Storage);
		assert!(failure.expired && failure.needs_attention());
	})
	.await
}

#[tokio::test]
async fn a_stalled_release_save_preserves_the_previous_step_and_releases_the_slot() {
	OutsideTx::test_root(async |outside| {
		let mut fx = Fixture::new(10);
		fx.worker = Arc::new(
			Arc::try_unwrap(fx.worker)
				.ok()
				.unwrap()
				.with_checkpoint_retry(Duration::from_millis(100)),
		);
		fx.storage.hang_on_step.store(2, Ordering::SeqCst);
		fx.runtime
			.model
			.reply(vec![call("slow_tool", json!({}))], "");
		let phase = tokio::time::timeout(Duration::from_secs(5), fx.run(outside, fx.space))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(phase, Some(RunPhase::WaitingForOperation));
		assert_eq!(fx.saved_and_last_step(), (1, 2));
		assert!(fx.ledger().failure().unwrap().expired);
	})
	.await
}

#[tokio::test(start_paused = true)]
async fn a_save_refusal_stops_retrying_raises_an_alert_and_tells_the_agent_once() {
	OutsideTx::test_root(async |outside| {
		let mut fx = Fixture::new(10);
		fx.worker = Arc::new(
			Arc::try_unwrap(fx.worker)
				.ok()
				.unwrap()
				.with_checkpoint_retry(Duration::from_secs(60)),
		);
		*fx.storage.refused.lock().unwrap() = Some(SaveFailureKind::InvalidRules { line: Some(2) });
		let model = &fx.runtime.model;
		model.reply(
			vec![call("human_request", json!({"question":"Which edition?"}))],
			"",
		);
		let started = Instant::now();
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForHuman)
		);
		// Non-transient refusal must not retry or wait out the retry window:
		// one Step save after inference plus one Release save before waiting.
		assert!(started.elapsed() < Duration::from_secs(1));
		assert_eq!(fx.storage.failed_copies.load(Ordering::SeqCst), 2);
		let ledger = fx.ledger();
		let failure = ledger.failure().expect("refusal is recorded");
		assert_eq!(failure.purpose, CheckpointPurpose::Release);
		assert!(failure.expired && failure.needs_attention());
		let snapshot = fx.repo.snapshot();
		let owner = snapshot.tenant.owner_identity_id;
		let alerts = snapshot.run_alerts(owner, Utc::now()).unwrap();
		assert!(alerts.iter().any(|alert| {
			alert.kind == aidash_domain::RunAlertKind::ScratchUnsaved
				&& alert.subject.as_deref() == Some("invalid_rules")
		}));

		// Answer the question and let the Run take two more model calls while the refusal persists.
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.answer_run(
					fx.space.task_id,
					fx.space.run_id,
					owner,
					json!("second edition"),
					now,
				)
			})
			.await
			.unwrap();
		model.reply(vec![call("participant_list", json!({}))], "");
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let prompts = model.prompts.lock().unwrap();
		assert_eq!(prompts.len(), 3);
		let notices = |prompt: &ModelRequest| -> usize {
			let ModelContext::Native(native) = &prompt.context else {
				panic!("expected Native request")
			};
			native
				.history
				.iter()
				.filter(|message| match message {
					NativeMessage::Data { envelope, .. } => {
						envelope.source == Source::PodNotice
							&& envelope.content["scratch_save_failed"] == "invalid_rules"
							&& envelope.content["message"]
								.as_str()
								.is_some_and(|words| words.contains("Line 2 of /.archiveignore"))
					}
					_ => false,
				})
				.count()
		};
		assert_eq!(notices(&prompts[0]), 0);
		assert_eq!(notices(&prompts[1]), 1);
		// The same failure is not appended a second time on the following model call.
		assert_eq!(notices(&prompts[2]), 1);
	})
	.await
}

#[tokio::test(start_paused = true)]
async fn a_remount_after_a_save_refusal_still_tells_the_agent_what_to_fix() {
	OutsideTx::test_root(async |outside| {
		let mut fx = Fixture::new(10);
		fx.worker = Arc::new(
			Arc::try_unwrap(fx.worker)
				.ok()
				.unwrap()
				.with_checkpoint_retry(Duration::from_secs(60)),
		);
		*fx.storage.refused.lock().unwrap() = Some(SaveFailureKind::InvalidRules { line: Some(2) });
		let model = &fx.runtime.model;
		model.reply(
			vec![call("human_request", json!({"question":"Which edition?"}))],
			"",
		);
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForHuman)
		);
		// Simulate lease handoff to a Worker whose mount fails after recovery commits, followed by
		// a third Worker that mounts cleanly and runs the next model call.
		let owner = fx.repo.snapshot().tenant.owner_identity_id;
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.answer_run(
					fx.space.task_id,
					fx.space.run_id,
					owner,
					json!("second edition"),
					now,
				)
			})
			.await
			.unwrap();
		fx.storage.is_gone.store(true, Ordering::SeqCst);
		fx.storage.fail_mount_once.store(true, Ordering::SeqCst);
		*fx.storage.refused.lock().unwrap() = None;
		assert!(fx.run(outside, fx.space).await.is_err());
		// Expire the crashed Worker's lease so the next Worker recovers again.
		fx.repo
			.set_time(fx.repo.snapshot().workspace.created_at + chrono::Duration::minutes(2));
		fx.storage.is_gone.store(true, Ordering::SeqCst);
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let prompts = model.prompts.lock().unwrap();
		let ModelContext::Native(native) = &prompts[1].context else {
			panic!("expected Native request")
		};
		assert!(native.history.iter().any(|message| {
			let NativeMessage::Data { envelope, .. } = message else {
				return false;
			};
			envelope.source == Source::PodNotice
				&& envelope.content["scratch_gap_detected"] == true
				&& envelope.content["scratch_recovery"]
					.as_str()
					.is_some_and(|words| words.contains("Line 2 of /.archiveignore is invalid"))
		}));
	})
	.await
}

/// Syncs `MemoryRepository`'s wall clock with Tokio's paused `Instant` so stall thresholds fire on
/// the real elapsed duration.
struct ClockedRepo {
	inner: MemoryRepository,
	base: DateTime<Utc>,
	origin: Instant,
}

impl ClockedRepo {
	fn sync(&self) {
		let delta = chrono::Duration::from_std(self.origin.elapsed()).unwrap_or_default();
		self.inner.set_time(self.base + delta);
	}
}

#[async_trait]
impl WorkspaceRepository for ClockedRepo {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.sync();
		self.inner.transact(outside, workspace, change).await
	}
	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.sync();
		self.inner.read_workspace(outside, workspace, inspect).await
	}
}

#[tokio::test(start_paused = true)]
async fn a_long_checkpoint_retry_window_is_not_cut_by_stall_reclamation() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		let auth = leased[0];
		// Record an old Step failure 35 minutes earlier so `first_at` predates MAX_RETRY.
		state
			.checkpoint_failed(
				auth,
				SaveFailureKind::Unstable,
				CheckpointPurpose::Step,
				false,
				now - chrono::Duration::minutes(35),
			)
			.unwrap();
		state.leave(auth, Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: auth.workspace_id,
			task_id: auth.task_id,
			run_id: auth.run_id,
		};
		let repo = Arc::new(ClockedRepo {
			inner: MemoryRepository::new(state),
			base: now,
			origin: Instant::now(),
		});
		let runtime = Arc::new(Environment::default());
		let storage = Arc::new(Storage::default());
		*storage.refused.lock().unwrap() = Some(SaveFailureKind::Unstable);
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage.clone(),
				Arc::new(crate::NoopExecutionPods),
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 10.try_into().unwrap(),
				},
				rx,
			)
			.unwrap()
			.with_checkpoint_retry(Duration::from_secs(1800)),
		);
		runtime.model.reply(vec![call("slow_tool", json!({}))], "");
		let started = Instant::now();
		let (_stop, stop_rx) = watch::channel(None);
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		// Must survive past 1500s stall reclaim on the synced repository clock, stop before a
		// zero-budget attempt, keep Unstable (not Storage), and never purge checkpoints.
		assert!(started.elapsed() >= Duration::from_secs(1770));
		assert!(started.elapsed() <= Duration::from_secs(1800));
		assert_eq!(phase, Some(RunPhase::WaitingForOperation));
		assert!(storage.purged.lock().unwrap().is_empty());
		let ledger = repo.inner.snapshot().tasks[&space.task_id]
			.scratch_ledger(space.run_id)
			.unwrap();
		let failure = ledger.failure().expect("expired failure recorded");
		assert_eq!(failure.kind, SaveFailureKind::Unstable);
		assert!(failure.expired && failure.needs_attention());
	})
	.await
}

/// Regression: each Run that ended retired the Pods of all that had ended before it.
#[tokio::test]
async fn a_run_that_ends_gives_up_its_own_scratch_space_alone() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(3, now);
		state.leave(leased[1], Leave::Retire, now).unwrap();
		state.leave(leased[2], Leave::Retire, now).unwrap();
		let fx = Fixture::of(state, leased[0], None, 4, now);
		fx.runtime.model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		assert_eq!(*fx.storage.purged.lock().unwrap(), [fx.space]);
	})
	.await
}

/// A repository whose transactions fail as long as somebody wants them to.
struct Flaky {
	inner: MemoryRepository,
	failure: Mutex<Option<fn() -> Error>>,
	failed: std::sync::atomic::AtomicUsize,
}
#[async_trait]
impl WorkspaceRepository for Flaky {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		let failure = *self.failure.lock().unwrap();
		if let Some(error) = failure {
			self.failed.fetch_add(1, Ordering::SeqCst);
			return Err(error());
		}
		self.inner.transact(outside, workspace, change).await
	}
	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.inner.read_workspace(outside, workspace, inspect).await
	}
}

/// How a Run with a lease of 30 seconds ends whose model takes 40, and how many renewals failed.
/// They fail with `failure` from the start until `outage` is over.
async fn renewals(outage: Duration, failure: fn() -> Error) -> (Result<Option<RunPhase>>, usize) {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (state, leased) = participants(1, now);
		let fx = Fixture::of(state, leased[0], None, 4, now);
		let repo = Arc::new(Flaky {
			inner: MemoryRepository::new(fx.repo.snapshot()),
			failure: Mutex::new(None),
			failed: Default::default(),
		});
		let settings = Settings {
			worker_id: "reader".into(),
			lease: Duration::from_secs(30),
			steps_per_slot: 1.try_into().unwrap(),
		};
		let slow = Arc::new(Slow(fx.runtime.clone()));
		let worker = Worker::new(
			repo.clone(),
			slow,
			fx.storage.clone(),
			Arc::new(crate::NoopExecutionPods),
			settings,
			fx.drain.subscribe(),
		);
		let worker = Arc::new(worker.unwrap());
		fx.runtime.model.reply(vec![call("retire", json!({}))], "");
		let (_stop, rx) = watch::channel(None);
		let trouble = async {
			fx.runtime.model.started.notified().await;
			*repo.failure.lock().unwrap() = Some(failure);
			tokio::time::sleep(outage).await;
			*repo.failure.lock().unwrap() = None;
		};
		let (phase, ()) = tokio::join!(worker.execute(outside, fx.space, rx), trouble);
		(phase, repo.failed.load(Ordering::SeqCst))
	})
	.await
}

/// The same environment, whose model answers after 40 seconds.
struct Slow(Arc<Environment>);
struct SlowModel(Arc<Transport>);
#[async_trait]
impl ModelProvider for SlowModel {
	async fn infer(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		let answer = self.0.infer(outside, request, progress).await;
		tokio::time::sleep(Duration::from_secs(40)).await;
		answer
	}
}
#[async_trait]
impl Runtime for Slow {
	fn free_slots(&self) -> u64 {
		self.0.free_slots()
	}
	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> Result<Binding> {
		let binding = self.0.bind(outside, run, attempt).await?;
		Ok(Binding {
			provider: Arc::new(SlowModel(self.0.model.clone())),
			..binding
		})
	}
	async fn invoke(&self, outside: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		self.0.invoke(outside, invocation).await
	}
	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> Result<ToolOutcome> {
		self.0.reconcile(outside, invocation).await
	}
	async fn take_turn(&self, outside: &mut OutsideTx, turn: acp::Turn) -> Result<()> {
		self.0.take_turn(outside, turn).await
	}
}

fn pool_timed_out() -> Error {
	Error::TemporaryDatabase("pool timed out".into())
}

/// Regression: one failed renewal threw the running step away with 20 seconds of the lease left.
#[tokio::test(start_paused = true)]
async fn a_short_database_outage_does_not_cut_a_step_whose_lease_still_runs() {
	let outage = Duration::from_millis(12_500);
	let (phase, failed) = renewals(outage, pool_timed_out).await;
	assert_eq!(phase.unwrap(), Some(RunPhase::Ready));
	assert_eq!(failed, 10, "from the 3rd second on, each second");
}

#[tokio::test(start_paused = true)]
async fn a_step_is_cut_before_a_lease_that_nobody_can_renew_runs_out() {
	let begun = Instant::now();
	let outage = Duration::from_secs(60);
	let (phase, failed) = renewals(outage, pool_timed_out).await;
	assert!(matches!(phase, Err(Error::TemporaryDatabase(_))));
	assert_eq!(failed, 26, "from the 3rd second to the 28th");
	// The outage itself is waited for as well.
	assert_eq!(begun.elapsed(), outage);
}

/// Asking again cannot bring back an authority that is gone.
#[tokio::test(start_paused = true)]
async fn a_refused_renewal_cuts_the_step_at_once() {
	let lost = || Error::Conflict("the lease belongs to another Worker".into());
	let (phase, failed) = renewals(Duration::from_secs(60), lost).await;
	assert!(matches!(phase, Err(Error::Conflict(_))));
	assert_eq!(failed, 1);
}

fn duty(title: &str) -> Value {
	json!({
		"title": title, "goal": "Review new messages",
		"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger": {"trigger_kind": "webhook", "trigger_config": {}}
	})
}

/// Regression: these ran in a transaction of their own, so a Worker that died before the receipt was
/// saved posted the same Message again or created a second Duty.
#[tokio::test]
async fn what_changes_the_shared_state_commits_with_its_receipt() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		fx.runtime.model.reply(
			vec![
				call(
					"goal_propose",
					json!({"proposed_text":"Read both editions","reason":"They differ"}),
				),
				call(
					"connection_request",
					json!({
						"name":"mail", "destinations":["example.org"], "operations":["read"],
						"reason":"To look for replies"
					}),
				),
				call("duty_create", json!({"definition":duty("Inbox")})),
				call("duty_update", json!({"duty_id":"unknown"})),
				call("retire", json!({})),
			],
			"",
		);
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		assert!(fx.runtime.invoked.lock().unwrap().is_empty());
		let state = fx.repo.snapshot();
		assert_eq!(state.duties.duties.len(), 1);
		let task = &state.tasks[&fx.space.task_id];
		let posted: Vec<_> = task.messages.iter().map(|m| m.body.as_str()).collect();
		assert_eq!(
			posted,
			[
				"Goal revision proposal:\nRead both editions\n\nReason: They differ",
				"Connection request `mail` for destinations [\"example.org\"] operations [\"read\"]: To look for replies",
			]
		);
		let statuses: Vec<_> = task
			.activities
			.iter()
			.filter(|row| {
				row.label.starts_with("duty_") || row.label.ends_with("propose") || row.label.ends_with("_request")
			})
			.map(|row| (row.label.as_str(), row.status.as_deref()))
			.collect();
		assert_eq!(statuses.len(), 4);
		assert_eq!(statuses[3], ("duty_update", Some("rejected")));
	})
	.await
}

#[test]
fn a_tool_of_the_shared_state_answers_with_what_it_made_or_the_words_of_its_refusal() {
	let now = Utc::now();
	let (mut state, leases) = participants(1, now);
	let auth = leases[0];
	let ask = |state: &mut WorkspaceState, tool, arguments: Value| match coordination::carry_out(
		state, auth, tool, &arguments, 1, now,
	) {
		Ok(Some(coordination::Effect::Done(data))) => data,
		Ok(_) => panic!("{tool:?} was left to the Runtime"),
		Err(error) => coordination::refused(error).unwrap(),
	};
	let proposal = json!({"proposed_text":"Read both editions","reason":"They differ"});
	let posted = ask(&mut state, BuiltinTool::GoalPropose, proposal);
	assert_eq!(posted, json!(state.tasks[&auth.task_id].messages[0]));
	assert_eq!(posted["board_kind"], "question");

	let made = ask(
		&mut state,
		BuiltinTool::DutyCreate,
		json!({"definition":duty("Inbox")}),
	);
	let id = *state.duties.duties.keys().next().unwrap();
	assert_eq!(made, json!(state.duties.duties[&id]));
	let change = json!({"duty_id":id,"definition":duty("Replies")});
	let revised = ask(&mut state, BuiltinTool::DutyUpdate, change.clone());
	assert_eq!(revised, json!(state.duties.duties[&id]));
	assert_eq!(revised["definition"]["title"], "Replies");

	let owner = state.tenant.owner_identity_id;
	let reviewed = state.duties.duties[&id].definition.clone();
	state.enable_duty(owner, id, &reviewed, now).unwrap();
	for (tool, arguments, words) in [
		(
			BuiltinTool::DutyUpdate,
			change,
			"only a draft Duty can be edited by an Agent",
		),
		(BuiltinTool::DutyUpdate, json!({}), "Invalid duty_id"),
		(BuiltinTool::DutyCreate, json!({}), "Invalid definition"),
		(
			BuiltinTool::GoalPropose,
			json!({"proposed_text":7}),
			"Invalid proposed_text",
		),
		(
			BuiltinTool::ConnectionRequest,
			json!({"name":"mail","destinations":"all"}),
			"Invalid destinations",
		),
	] {
		let expected = AgentResult::rejected(&ArgumentRefusal::NotDecoded {
			words: words.into(),
		});
		assert_eq!(ask(&mut state, tool, arguments), json!(expected));
	}
	assert_eq!(state.tasks[&auth.task_id].messages.len(), 1);
}

#[tokio::test]
async fn first_inference_uses_only_the_volatile_suffix_for_automatic_recall() {
	OutsideTx::test_root(async |outside| {
		let fx = Fixture::new(10);
		fx.repo
			.transact(outside, fx.space.workspace_id, |state, now| {
				state.create_note(
					Principal::Person(state.tenant.owner_identity_id),
					NoteContent {
						title: "List the missing pages".into(),
						body: "A short-lived margin hint".into(),
						tags: Default::default(),
					},
					None,
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();
		let model = &fx.runtime.model;
		model.reply(vec![call("participant_list", json!({}))], "");
		model.reply(vec![call("retire", json!({}))], "");
		fx.run(outside, fx.space).await.unwrap();
		let requests = model.prompts.lock().unwrap();
		assert_eq!(requests.len(), 2);
		for (i, request) in requests.iter().enumerate() {
			let ModelContext::Native(native) = &request.context else {
				panic!("Native context")
			};
			assert_eq!(native.volatile.contains("short-lived margin hint"), i == 0);
			assert!(
				!serde_json::to_string(&(&native.attachments, &native.history))
					.unwrap()
					.contains("short-lived margin hint")
			);
		}
		assert_eq!(requests[0].instructions, requests[1].instructions);
	})
	.await;
}

#[derive(Default)]
struct RecordingPods {
	events: Arc<Mutex<Vec<String>>>,
	renews: std::sync::atomic::AtomicUsize,
	fail_suspend: AtomicBool,
}

#[async_trait]
impl crate::ExecutionPods for RecordingPods {
	async fn renew(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<()> {
		self.renews.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}

	async fn suspend(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<bool> {
		self.events.lock().unwrap().push("suspend".into());
		if self.fail_suspend.load(Ordering::SeqCst) {
			return Err(Error::Unavailable("pod suspend unconfirmed".into()));
		}
		Ok(true)
	}

	async fn leave(&self, _: &mut OutsideTx, _: RunAuthority, how: crate::PodLeave) -> Result<()> {
		let label = match how {
			crate::PodLeave::Idle => "leave:idle".into(),
			crate::PodLeave::Release(reason) => format!("leave:release:{reason}"),
		};
		self.events.lock().unwrap().push(label);
		Ok(())
	}
}

struct TracingStorage {
	inner: Arc<Storage>,
	events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ScratchStorage for TracingStorage {
	async fn is_mounted(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		self.inner.is_mounted(outside, auth).await
	}

	async fn verify(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		self.inner.verify(outside, auth, record).await
	}

	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()> {
		self.inner.mount(outside, auth, record).await
	}

	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		self.events
			.lock()
			.unwrap()
			.push(format!("checkpoint:{purpose}"));
		self.inner.checkpoint(outside, auth, step, purpose).await
	}

	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		self.inner.purge(outside, space).await
	}
}

struct TracingRepo {
	inner: MemoryRepository,
	events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl WorkspaceRepository for TracingRepo {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		let events = self.events.clone();
		self.inner
			.transact(outside, workspace, move |state, now| {
				let before = state
					.tasks
					.values()
					.flat_map(|t| t.runs.values())
					.map(|r| (r.id, r.phase, r.scratch_checkpoint_id))
					.collect::<Vec<_>>();
				let out = change(state, now)?;
				let after = state
					.tasks
					.values()
					.flat_map(|t| t.runs.values())
					.map(|r| (r.id, r.phase, r.scratch_checkpoint_id))
					.collect::<Vec<_>>();
				if before != after {
					events.lock().unwrap().push("commit".into());
				}
				Ok(out)
			})
			.await
	}

	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.inner.read_workspace(outside, workspace, inspect).await
	}
}

#[tokio::test]
async fn let_go_orders_suspend_checkpoint_commit_then_idle_or_save_failed() {
	for save_fails in [false, true] {
		OutsideTx::test_root(async |outside| {
			let now = Utc::now();
			let (mut state, leased) = participants(1, now);
			state.leave(leased[0], Leave::Yield, now).unwrap();
			let space = ScratchSpace {
				workspace_id: leased[0].workspace_id,
				task_id: leased[0].task_id,
				run_id: leased[0].run_id,
			};
			let events = Arc::new(Mutex::new(Vec::<String>::new()));
			let repo = Arc::new(TracingRepo {
				inner: MemoryRepository::new(state),
				events: events.clone(),
			});
			let runtime = Arc::new(Environment::default());
			let storage_inner = Arc::new(Storage::default());
			if save_fails {
				*storage_inner.refused.lock().unwrap() = Some(SaveFailureKind::QuotaExceeded {
					bytes: 2048,
					limit: 1024,
					largest: Vec::new(),
				});
			}
			let storage = Arc::new(TracingStorage {
				inner: storage_inner,
				events: events.clone(),
			});
			let pods = Arc::new(RecordingPods {
				events: events.clone(),
				..Default::default()
			});
			let (_drain, rx) = watch::channel(false);
			let worker = Arc::new(
				Worker::new(
					repo.clone(),
					runtime.clone(),
					storage,
					pods,
					Settings {
						worker_id: "reader".into(),
						lease: Duration::from_secs(30),
						steps_per_slot: 1.try_into().unwrap(),
					},
					rx,
				)
				.unwrap()
				.with_checkpoint_retry(Duration::ZERO),
			);
			runtime
				.model
				.reply(vec![call("participant_list", json!({}))], "");
			let (_stop, stop_rx) = watch::channel(None);
			let phase = worker.execute(outside, space, stop_rx).await.unwrap();
			assert_eq!(phase, Some(RunPhase::Ready));
			let log = events.lock().unwrap().clone();
			let suspend_at = log.iter().position(|e| e == "suspend").expect("suspend");
			let cp_at = log
				.iter()
				.position(|e| e == "checkpoint:release")
				.expect("release checkpoint");
			let commit_at = log
				.iter()
				.rposition(|e| e == "commit")
				.expect("yield commit");
			let expected_leave = if save_fails {
				"leave:release:save_failed"
			} else {
				"leave:idle"
			};
			let leave_at = log
				.iter()
				.position(|e| e == expected_leave)
				.unwrap_or_else(|| panic!("missing {expected_leave} in {log:?}"));
			assert!(
				suspend_at < cp_at && cp_at < commit_at && commit_at < leave_at,
				"wrong order: {log:?}"
			);
		})
		.await;
	}
}

#[tokio::test(start_paused = true)]
async fn pause_interrupt_saves_yields_releases_pod_without_stopping_and_long_call_renews_pod() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(ClockedRepo {
			inner: MemoryRepository::new(state),
			base: now,
			origin: Instant::now(),
		});
		let runtime = Arc::new(Environment::default());
		let storage = Arc::new(TracingStorage {
			inner: Arc::new(Storage::default()),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let slow = Arc::new(Slow(runtime.clone()));
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				slow,
				storage,
				pods.clone(),
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 4.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		runtime.model.reply(vec![call("retire", json!({}))], "");
		let (stop, stop_rx) = watch::channel(None);
		let trigger = async {
			runtime.model.started.notified().await;
			// Hold past 10s so hold_lease triggers at least one ExecutionPods::renew.
			tokio::time::sleep(Duration::from_secs(12)).await;
			// Pause the Run in DB and send Interrupt::Paused.
			let snapshot = repo.inner.snapshot();
			let requester = snapshot.tasks[&space.task_id].task.requester_identity_id;
			let repo_bg = repo.clone();
			tokio::spawn(async move {
				OutsideTx::test_root(async |o| {
					repo_bg
						.transact(o, space.workspace_id, move |state, at| {
							state.pause_run(space.task_id, space.run_id, requester, at)?;
							Ok(())
						})
						.await
						.unwrap();
				})
				.await;
			})
			.await
			.unwrap();
			stop.send_replace(Some(Interrupt::Paused));
		};
		let (phase, ()) = tokio::join!(worker.execute(outside, space, stop_rx), trigger);
		assert_eq!(phase.unwrap(), Some(RunPhase::Ready));
		assert!(
			pods.renews.load(Ordering::SeqCst) >= 1,
			"expected pod renew"
		);
		let run = repo.inner.snapshot().tasks[&space.task_id].runs[&space.run_id].clone();
		assert_eq!(run.phase, RunPhase::Ready);
		assert!(run.paused_at.is_some());
		let log = events.lock().unwrap().clone();
		assert!(log.contains(&"suspend".to_owned()), "{log:?}");
		assert!(log.contains(&"checkpoint:release".to_owned()), "{log:?}");
		assert!(log.contains(&"leave:release:paused".to_owned()), "{log:?}");
	})
	.await;
}

#[tokio::test]
async fn slot_yield_after_tool_runs_post_suspend_release_checkpoint_and_notes_pod_leave() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		let storage = Arc::new(TracingStorage {
			inner: Arc::new(Storage::default()),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 2.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		runtime
			.model
			.reply(vec![call("workspace_tool", json!({}))], "");
		let (_stop, stop_rx) = watch::channel(None);
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		assert_eq!(phase, Some(RunPhase::Ready));
		let log = events.lock().unwrap().clone();
		let step_cp = log
			.iter()
			.position(|e| e == "checkpoint:step")
			.expect("pre-suspend step checkpoint");
		let suspend_at = log.iter().position(|e| e == "suspend").expect("suspend");
		let release_cp = log
			.iter()
			.position(|e| e == "checkpoint:release")
			.expect("post-suspend release checkpoint");
		let leave_at = log
			.iter()
			.position(|e| e == "leave:idle")
			.expect("leave idle");
		assert!(
			step_cp < suspend_at && suspend_at < release_cp && release_cp < leave_at,
			"expected step checkpoint then suspend -> release checkpoint -> idle, got: {log:?}"
		);
		let snapshot = repo.inner.snapshot();
		let (_, recorded_leave) = snapshot.tasks[&space.task_id].pod_leaves[&space.run_id];
		assert_eq!(recorded_leave, crate::PodLeave::Idle);
	})
	.await;
}

#[tokio::test]
async fn throttled_inference_runs_suspend_release_checkpoint_and_leaves_pod_idle() {
	use aidash_application::recovery::ProviderThrottle;
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		runtime
			.model
			.replies
			.lock()
			.unwrap()
			.push_back(Err(Error::Port(Box::new(ProviderThrottle {
				status: 429,
				retry_after: Some(Duration::from_secs(20)),
				reason: "busy".into(),
			}))));
		let storage = Arc::new(TracingStorage {
			inner: Arc::new(Storage::default()),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime,
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 3.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (_stop, stop_rx) = watch::channel(None);
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		assert_eq!(phase, Some(RunPhase::WaitingForOperation));
		let log = events.lock().unwrap().clone();
		let suspend_at = log.iter().position(|e| e == "suspend").expect("suspend");
		let release_cp = log
			.iter()
			.position(|e| e == "checkpoint:release")
			.expect("release checkpoint");
		let leave_at = log
			.iter()
			.position(|e| e == "leave:idle")
			.expect("leave idle");
		assert!(
			suspend_at < release_cp && release_cp < leave_at,
			"expected suspend -> release checkpoint -> idle, got: {log:?}"
		);
		let snapshot = repo.inner.snapshot();
		let (_, recorded_leave) = snapshot.tasks[&space.task_id].pod_leaves[&space.run_id];
		assert_eq!(recorded_leave, crate::PodLeave::Idle);
	})
	.await;
}

#[tokio::test]
async fn suspend_failure_blocks_checkpoint_yield_and_idle_transition() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		runtime
			.model
			.reply(vec![call("participant_list", json!({}))], "");
		let storage = Arc::new(TracingStorage {
			inner: Arc::new(Storage::default()),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			fail_suspend: AtomicBool::new(true),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime,
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 1.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (_stop, stop_rx) = watch::channel(None);
		let err = worker.execute(outside, space, stop_rx).await.unwrap_err();
		assert!(matches!(err, Error::Unavailable(_)), "unexpected: {err:?}");
		let log = events.lock().unwrap().clone();
		assert!(log.contains(&"suspend".to_owned()), "{log:?}");
		assert!(
			!log.contains(&"checkpoint:release".to_owned()),
			"must not checkpoint after failed suspend: {log:?}"
		);
		assert!(
			!log.iter().any(|e| e.starts_with("leave:")),
			"must not leave pod after failed suspend: {log:?}"
		);
		let snapshot = repo.inner.snapshot();
		let task = &snapshot.tasks[&space.task_id];
		assert_eq!(task.runs[&space.run_id].phase, RunPhase::Running);
		assert!(!task.pod_leaves.contains_key(&space.run_id));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn initial_pause_skips_unmounted_save_and_renews_lease_on_mounted_save_failure() {
	// Case 1: unmounted before restore -> skips release_copy, releases as Paused.
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(ClockedRepo {
			inner: MemoryRepository::new(state),
			base: now,
			origin: Instant::now(),
		});
		let storage_inner = Arc::new(Storage::default());
		storage_inner.is_gone.store(true, Ordering::SeqCst);
		let storage = Arc::new(TracingStorage {
			inner: storage_inner,
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				Arc::new(Environment::default()),
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 2.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (_stop, stop_rx) = watch::channel(Some(Interrupt::Paused));
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		assert_eq!(phase, Some(RunPhase::Ready));
		let log = events.lock().unwrap().clone();
		assert!(log.contains(&"suspend".to_owned()), "{log:?}");
		assert!(
			!log.contains(&"checkpoint:release".to_owned()),
			"unmounted pause must skip release checkpoint: {log:?}"
		);
		assert!(log.contains(&"leave:release:paused".to_owned()), "{log:?}");
		let (_, recorded_leave) =
			repo.inner.snapshot().tasks[&space.task_id].pod_leaves[&space.run_id];
		assert_eq!(
			recorded_leave,
			crate::PodLeave::Release(aidash_domain::PodReason::Paused)
		);
	})
	.await;

	// Case 2: mounted with transient save failure longer than the 30s lease ->
	// hold_lease keeps renewing the lease, then records Release(SaveFailed) on expiry.
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(ClockedRepo {
			inner: MemoryRepository::new(state),
			base: now,
			origin: Instant::now(),
		});
		let storage_inner = Arc::new(Storage::default());
		storage_inner.is_broken.store(true, Ordering::SeqCst);
		let storage = Arc::new(TracingStorage {
			inner: storage_inner,
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				Arc::new(Environment::default()),
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(12),
					steps_per_slot: 2.try_into().unwrap(),
				},
				rx,
			)
			.unwrap()
			.with_checkpoint_retry(Duration::from_secs(20)),
		);
		let (_stop, stop_rx) = watch::channel(Some(Interrupt::Paused));
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		assert_eq!(phase, Some(RunPhase::Ready));
		let log = events.lock().unwrap().clone();
		assert!(log.contains(&"checkpoint:release".to_owned()), "{log:?}");
		assert!(
			log.contains(&"leave:release:save_failed".to_owned()),
			"failed pause save must release as save_failed: {log:?}"
		);
		let (_, recorded_leave) =
			repo.inner.snapshot().tasks[&space.task_id].pod_leaves[&space.run_id];
		assert_eq!(
			recorded_leave,
			crate::PodLeave::Release(aidash_domain::PodReason::SaveFailed)
		);
	})
	.await;
}

#[tokio::test]
async fn memory_lookup_after_save_yields_idle_not_save_failed() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		runtime
			.model
			.reply(vec![call("memory_lookup", json!({"query": "status"}))], "");
		runtime
			.model
			.reply(vec![call("participant_list", json!({}))], "");
		let storage = Arc::new(TracingStorage {
			inner: Arc::new(Storage::default()),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime,
				storage,
				pods,
				Settings {
					worker_id: "reader".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 4.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (_stop, stop_rx) = watch::channel(None);
		let phase = worker.execute(outside, space, stop_rx).await.unwrap();
		assert_eq!(phase, Some(RunPhase::Ready));
		let log = events.lock().unwrap().clone();
		assert!(log.contains(&"suspend".to_owned()), "{log:?}");
		assert!(log.contains(&"checkpoint:release".to_owned()), "{log:?}");
		assert!(
			log.contains(&"leave:idle".to_owned()),
			"successful save before memory_lookup must leave Idle: {log:?}"
		);
		assert!(
			!log.contains(&"leave:release:save_failed".to_owned()),
			"must not mark save_failed after successful save: {log:?}"
		);
		let (_, recorded_leave) =
			repo.inner.snapshot().tasks[&space.task_id].pod_leaves[&space.run_id];
		assert_eq!(recorded_leave, crate::PodLeave::Idle);
	})
	.await;
}

#[tokio::test]
async fn recovery_details_tool_returns_full_package_history_and_restore_uses_pod_facts() {
	struct ReplacedPod;
	#[async_trait::async_trait]
	impl crate::ExecutionPods for ReplacedPod {
		async fn renew(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<()> {
			Ok(())
		}
		async fn suspend(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<bool> {
			Ok(false)
		}
		async fn leave(
			&self,
			_: &mut OutsideTx,
			_: RunAuthority,
			_: crate::PodLeave,
		) -> Result<()> {
			Ok(())
		}
		async fn recovery_facts(
			&self,
			_: &mut OutsideTx,
			_: RunAuthority,
		) -> Result<crate::PodRecoveryFacts> {
			Ok(crate::PodRecoveryFacts {
				pod_replaced: true,
				replacement_reason: Some("out_of_memory".into()),
				current_image: Some(
					"ghcr.io/aidash/base@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
						.into(),
				),
			})
		}
	}

	let now = Utc::now();
	let (mut state, leases) = aidash_application::test_support::participants(1, now);
	let auth = leases[0];
	state
		.pin_image(
			auth,
			"ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
			now,
		)
		.unwrap();
	let changes: Vec<_> = (0..24)
		.map(|i| aidash_domain::OsPackageChange {
			change: aidash_domain::PackageChangeKind::Installed,
			manager: aidash_domain::OsPackageManager::Dpkg,
			name: format!("tool-pkg-{i}"),
			previous: None,
			version: Some("2.0".into()),
			source: Some("deb.debian.org/debian bookworm/main".into()),
			at: now,
		})
		.collect();
	state.record_packages(auth, changes, now).unwrap();
	let mut copy = CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Step,
		through_step: 1,
		generation: auth.generation,
		sha256: "c".repeat(64),
		bytes: 512,
		archive: aidash_domain::StoredArchive {
			sha256: "d".repeat(64),
			size: 256,
			generation: 2,
		},
		saved_at: now,
		excluded: vec!["node_modules/".into()],
		excluded_more: 0,
		image_digest: None,
	};
	state.commit_checkpoint(auth, copy.clone(), now).unwrap();
	state
		.leave(auth, aidash_domain::task::Leave::Yield, now)
		.unwrap();
	let next = state
		.acquire(
			auth.task_id,
			auth.run_id,
			"w2",
			chrono::Duration::hours(1),
			now,
		)
		.unwrap();

	let repo = Arc::new(MemoryRepository::new(state));
	let storage = Storage {
		is_gone: AtomicBool::new(true),
		..Default::default()
	};
	copy.generation = next.generation;
	OutsideTx::test_root(async |outside| {
		let custom_quota = 2 * 1024 * 1024 * 1024;
		// Recovery must enrich the report with PodRecoveryFacts from ExecutionPods
		// and store the Deployment's configured checkpoint quota (R2-L1).
		crate::recovery::restore(
			outside,
			repo.as_ref(),
			&storage,
			&ReplacedPod,
			next,
			custom_quota,
		)
		.await
		.unwrap();
		// `recovery_details` rejects unexpected arguments.
		assert!(
			crate::coordination::recovery_details(
				outside,
				repo.as_ref(),
				next,
				&json!({"unexpected": true}),
				custom_quota,
			)
			.await
			.is_err()
		);
		let ToolOutcome::Returned(AgentResult::Done { data }) =
			crate::coordination::recovery_details(
				outside,
				repo.as_ref(),
				next,
				&json!({}),
				custom_quota,
			)
			.await
			.unwrap()
		else {
			panic!("expected Done from recovery_details");
		};
		assert_eq!(data["os_packages"].as_array().unwrap().len(), 24);
		assert_eq!(data["excluded"], json!(["node_modules/"]));
		assert_eq!(data["recovery"]["pod_replaced"], true);
		assert_eq!(data["recovery"]["pod_replacement_reason"], "out_of_memory");
		assert_eq!(data["recovery"]["rebuild_needed"], true);
		assert_eq!(data["recovery"]["os_packages_changed"], 24);
		assert_eq!(data["environment"]["storage"]["quota_bytes"], custom_quota);
	})
	.await;
}

#[tokio::test]
async fn acp_work_checkpoints_surface_in_recovery_details_with_fallback_size_and_previous_status() {
	let now = Utc::now();
	let (mut state, leases) = aidash_application::test_support::participants(1, now);
	let auth = leases[0];
	let t1 = now + chrono::Duration::seconds(10);
	let t2 = now + chrono::Duration::seconds(20);
	let op1: aidash_domain::ids::OperationId = Uuid::new_v4().into();
	let op2: aidash_domain::ids::OperationId = Uuid::new_v4().into();
	// Seed pre-existing ACP WorkCheckpoints with both latest and fallback copies (M6).
	state
		.task_mut(auth.task_id)
		.unwrap()
		.keep(
			auth.run_id,
			"acp_work_checkpoints",
			&json!({
				"latest": { "operation": op2, "size": 300, "saved_at": t2, "digest": "2".repeat(64) },
				"fallback": { "operation": op1, "size": 200, "saved_at": t1, "digest": "1".repeat(64) },
				"failed_at": null,
				"recovery_gap": false
			}),
		)
		.unwrap();
	let custom_quota = 2 * 1024 * 1024 * 1024;
	let repo = Arc::new(MemoryRepository::new(state));
	OutsideTx::test_root(async |outside| {
		let ToolOutcome::Returned(AgentResult::Done { data }) =
			crate::coordination::recovery_details(
				outside,
				repo.as_ref(),
				auth,
				&json!({}),
				custom_quota,
			)
			.await
			.unwrap()
		else {
			panic!("expected Done from recovery_details");
		};
		assert_eq!(data["environment"]["checkpoint"]["archive_bytes"], 300);
		assert_eq!(data["environment"]["storage"]["used_bytes"], 500);
		assert_eq!(data["environment"]["storage"]["quota_bytes"], custom_quota);
		assert_eq!(data["environment"]["recovery"]["status"], "none");

		// Simulate fallback recovery where latest failed verification and fallback survived -> status = "previous".
		repo.transact(outside, auth.workspace_id, move |state, now| {
			state.task_mut(auth.task_id)?.keep(
				auth.run_id,
				"acp_work_checkpoints",
				&json!({
					"latest": { "operation": op1, "size": 200, "saved_at": t1, "digest": "1".repeat(64) },
					"fallback": null,
					"failed_at": null,
					"recovery_gap": true
				}),
			)?;
			state.record_acp_work_recovered(auth, Some((t1, 200)), 200, custom_quota, now)
		})
		.await
		.unwrap();
		let ToolOutcome::Returned(AgentResult::Done { data }) =
			crate::coordination::recovery_details(
				outside,
				repo.as_ref(),
				auth,
				&json!({}),
				custom_quota,
			)
			.await
			.unwrap()
		else {
			panic!("expected Done from recovery_details");
		};
		assert_eq!(data["environment"]["checkpoint"]["archive_bytes"], 200);
		assert_eq!(data["environment"]["storage"]["used_bytes"], 200);
		assert_eq!(data["environment"]["storage"]["quota_bytes"], custom_quota);
		assert_eq!(data["environment"]["recovery"]["status"], "previous");
		assert_eq!(data["environment"]["recovery"]["gap"], true);
	})
	.await;
}

#[tokio::test]
async fn delayed_acp_completion_commits_work_and_environment_after_lease_takeover() {
	let now = Utc::now();
	let (mut state, leases) = aidash_application::test_support::participants(1, now);
	let first = leases[0];
	let op: aidash_domain::ids::OperationId = Uuid::new_v4().into();
	let custom_quota = 2 * 1024 * 1024 * 1024;
	state
		.reserve_inference(
			aidash_domain::budgets::NewReservation {
				attempt_id: op.get().into(),
				tenant_id: state.tenant.id,
				authority: first,
				purpose: aidash_domain::RunKind::Participant.into(),
				request_digest: aidash_domain::digest::raw_hex_sha256(b"hello"),
				payment: aidash_domain::budgets::Payment::Included,
			},
			aidash_application::coordination::InferenceRoute {
				model: "claude_code".into(),
				connection_id: None,
			},
			now,
		)
		.unwrap();
	// Open a turn under the first lease and stage its pending work archive.
	let agent = aidash_domain::external_agent::ExternalAgentSnapshot {
		entry: aidash_domain::registry::EntityRef {
			id: "agent-1".into(),
			version: "1".into(),
		},
		harness: aidash_domain::external_agent::Harness::ClaudeCode,
		model: None,
		connection_id: None,
		guidance: None,
	};
	state
		.task_mut(first.task_id)
		.unwrap()
		.keep(
			first.run_id,
			"acp",
			&json!({
				"open": {
					"pending_work": {
						"operation": op,
						"size": 4096,
						"saved_at": now,
						"digest": "a".repeat(64)
					},
					"operation": op,
					"generation": first.generation,
					"started_at": now,
					"role": aidash_domain::RunKind::Participant,
					"goal": 1,
					"agent": agent,
					"auth_mode": aidash_domain::external_agent::ExternalAgentAuthMode::SubscriptionOAuth,
					"uses": aidash_domain::task::specialist::WorkingSet::default(),
					"prompt": "hello",
					"parts": [],
					"seen": null,
					"model": null,
					"context": null,
					"receipts": [],
					"parting": null,
					"orphaned_at": null,
					"active_gateway_attempts": []
				}
			}),
		)
		.unwrap();
	// Lease moves to a second Worker (new ExecutionGeneration) BEFORE the delayed completion arrives.
	state
		.leave(first, aidash_domain::task::Leave::Yield, now)
		.unwrap();
	let second = state
		.acquire(
			first.task_id,
			first.run_id,
			"w2",
			chrono::Duration::hours(1),
			now,
		)
		.unwrap();
	assert_ne!(first.generation, second.generation);
	let repo = Arc::new(MemoryRepository::new(state));
	OutsideTx::test_root(async |outside| {
		// R2-H4: Delayed completion under `first` authority MUST succeed and update RunEnvironment.
		crate::acp::complete_with_quota(
			outside,
			repo.as_ref(),
			first,
			op,
			crate::acp::Completion {
				reply: crate::acp::Report {
					outcome: crate::acp::Outcome::Stopped {
						reason: "end_turn".into(),
					},
					final_text: Some("done".into()),
					model: None,
					session: None,
					prompt_queued: Some(true),
					usage: None,
				},
				write_back_failed: vec![],
			},
			custom_quota,
		)
		.await
		.unwrap();
		let env = repo
			.read_task(outside, second.workspace_id, second.task_id, move |s, _| {
				s.task(second.task_id)?.environment(second.run_id)
			})
			.await
			.unwrap();
		assert_eq!(env.checkpoint.as_ref().unwrap().archive_bytes, 4096);
		assert_eq!(env.storage.used_bytes, 4096);
		assert_eq!(env.storage.quota_bytes, custom_quota);
	})
	.await;
}

/// CK15: An explicit stop (`stop_task` + `Interrupt::Stopped`) while a Run is executing
/// quiesces the Pod, commits a final `Release` checkpoint under `SettlingReason::Stop`,
/// releases the Pod immediately (`RunEnded`), retains the checkpoint until Task outcome
/// delivery (`mark_delivered`), and purges it during post-delivery `reclaim`.
#[tokio::test]
async fn explicit_stop_saves_final_checkpoint_releases_pod_and_purges_after_outcome_delivery() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		let storage_inner = Arc::new(Storage::default());
		let storage = Arc::new(TracingStorage {
			inner: storage_inner.clone(),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage.clone(),
				pods,
				Settings {
					worker_id: "stopper".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 4.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (stop, stop_rx) = watch::channel(None);
		let trigger = async {
			runtime.model.started.notified().await;
			let snapshot = repo.inner.snapshot();
			let requester = snapshot.tasks[&space.task_id].task.requester_identity_id;
			let repo_bg = repo.clone();
			tokio::spawn(async move {
				OutsideTx::test_root(async |o| {
					repo_bg
						.transact(o, space.workspace_id, move |state, at| {
							state.stop_task(space.task_id, requester, at)
						})
						.await
						.unwrap();
				})
				.await;
			})
			.await
			.unwrap();
			stop.send_replace(Some(Interrupt::Stopped));
		};
		let (phase, ()) = tokio::join!(worker.execute(outside, space, stop_rx), trigger);
		assert_eq!(phase.unwrap(), Some(RunPhase::Stopped));

		// Pod was quiesced (suspend), final Release checkpoint was captured, and Pod was
		// discarded immediately with `run_ended`.
		let log = events.lock().unwrap().clone();
		let suspend_at = log.iter().position(|e| e == "suspend").expect("suspend");
		let release_cp = log
			.iter()
			.position(|e| e == "checkpoint:release")
			.expect("final stop release checkpoint");
		let leave_at = log
			.iter()
			.position(|e| e == "leave:release:run_ended")
			.expect("immediate pod release on stop");
		assert!(
			suspend_at < release_cp && release_cp < leave_at,
			"expected suspend -> checkpoint:release -> leave:release:run_ended, got {log:?}"
		);

		// Final checkpoint is committed and RETAINED while Task outcome is undelivered.
		let snapshot = repo.inner.snapshot();
		let task = &snapshot.tasks[&space.task_id];
		assert!(task.delivered_at.is_none());
		assert!(task.scratch_settling(space.run_id).unwrap().is_none());
		let newest = task
			.scratch_ledger(space.run_id)
			.unwrap()
			.newest()
			.cloned()
			.expect("final stop checkpoint committed");
		assert_eq!(newest.purpose, CheckpointPurpose::Release);
		assert!(
			storage_inner.purged.lock().unwrap().is_empty(),
			"stop checkpoint must NOT be purged before Task outcome delivery"
		);

		// Reclaiming before outcome delivery still retains the stop checkpoint.
		recovery::reclaim(
			outside,
			repo.as_ref(),
			storage.as_ref(),
			space.workspace_id,
			space.task_id,
		)
		.await
		.unwrap();
		assert!(storage_inner.purged.lock().unwrap().is_empty());

		// Delivering the Task outcome marks delivered and purges the retained stop checkpoint.
		#[derive(Default)]
		struct Sink(Mutex<Vec<Outcome>>);
		#[async_trait]
		impl OutcomeSink for Sink {
			async fn deliver(&self, _: &mut OutsideTx, outcome: Outcome) -> Result<()> {
				self.0.lock().unwrap().push(outcome);
				Ok(())
			}
		}
		let sink = Sink::default();
		assert!(
			terminal::deliver(
				outside,
				repo.as_ref(),
				storage.as_ref(),
				&sink,
				space.workspace_id,
				space.task_id,
			)
			.await
			.unwrap()
		);
		assert_eq!(sink.0.lock().unwrap().len(), 1);
		assert_eq!(*storage_inner.purged.lock().unwrap(), [space]);
	})
	.await;
}

/// CK15: Access loss (`Interrupt::AccessLost`) skips final checkpointing and purges immediately.
#[tokio::test]
async fn access_loss_skips_stop_checkpoint_and_purges_immediately() {
	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let events = Arc::new(Mutex::new(Vec::<String>::new()));
		let repo = Arc::new(TracingRepo {
			inner: MemoryRepository::new(state),
			events: events.clone(),
		});
		let runtime = Arc::new(Environment::default());
		let storage_inner = Arc::new(Storage::default());
		let storage = Arc::new(TracingStorage {
			inner: storage_inner.clone(),
			events: events.clone(),
		});
		let pods = Arc::new(RecordingPods {
			events: events.clone(),
			..Default::default()
		});
		let (_drain, rx) = watch::channel(false);
		let worker = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage,
				pods,
				Settings {
					worker_id: "revoker".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 4.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		let (stop, stop_rx) = watch::channel(None);
		let trigger = async {
			runtime.model.started.notified().await;
			stop.send_replace(Some(Interrupt::AccessLost));
		};
		let (phase, ()) = tokio::join!(worker.execute(outside, space, stop_rx), trigger);
		assert_eq!(phase.unwrap(), Some(RunPhase::Stopped));

		let log = events.lock().unwrap().clone();
		assert!(
			!log.contains(&"checkpoint:release".to_owned()),
			"access loss must never save a final checkpoint: {log:?}"
		);
		assert!(
			log.contains(&"leave:release:run_ended".to_owned()),
			"access loss must release Pod immediately: {log:?}"
		);
		assert_eq!(*storage_inner.purged.lock().unwrap(), [space]);
	})
	.await;
}

/// AC8: `file_read(as: "image")` attaches `ContentPart::EncodedImage` to the next `ModelRequest`,
/// records image inspection details in `RunActivity`, and re-resolves across lease handoffs.
#[tokio::test]
async fn file_read_as_image_attaches_encoded_image_and_records_activity() {
	use aidash_domain::{
		media::{MediaReference, ModelMedia, ScratchImageSelection},
		provider::{ContentPart, EncodedImageBuilder, wire},
	};
	// Valid 1x1 PNG bytes.
	const TINY_PNG: &[u8] = &[
		0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
		0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
		0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
		0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
		0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
	];

	fn encoded_png() -> (ContentPart, String) {
		let mut builder = EncodedImageBuilder::new("image/png").unwrap();
		builder.push(TINY_PNG).unwrap();
		let part = builder.finish().unwrap();
		let sha256 = match &part {
			ContentPart::EncodedImage { sha256, .. } => sha256.clone(),
			_ => unreachable!(),
		};
		(part, sha256)
	}

	struct ImageRuntime {
		model: Arc<Transport>,
		resolved_calls: AtomicU64,
	}

	#[async_trait]
	impl Runtime for ImageRuntime {
		fn free_slots(&self) -> u64 {
			1
		}
		async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
			Ok(Binding {
				route: aidash_application::coordination::InferenceRoute {
					model: "vision".into(),
					connection_id: None,
				},
				instructions: "Inspect slides.".into(),
				input_format: InputFormat::Chat,
				max_output_tokens: None,
				context_window: 1_000_000,
				cache_keys: None,
				cache_breakpoints: false,
				tools: vec![
					ToolSpec {
						name: "file_read".into(),
						description: "Read a file or image.".into(),
						parameters: json!({"type":"object"}),
					},
					ToolSpec {
						name: "retire".into(),
						description: "Leave.".into(),
						parameters: json!({"type":"object"}),
					},
				],
				provider: self.model.clone(),
				progress: Arc::new(NoProgress),
			})
		}
		async fn invoke(&self, _: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
			assert_eq!(invocation.call.name, "file_read");
			assert_eq!(invocation.call.arguments["as"], "image");
			let path = invocation.call.arguments["path"]
				.as_str()
				.unwrap()
				.to_owned();
			let (part, sha256) = encoded_png();
			Ok(ToolOutcome::Image {
				result: AgentResult::Done {
					data: json!({
						"path": path,
						"as": "image",
						"media_type": "image/png",
						"bytes": TINY_PNG.len(),
						"width": 1,
						"height": 1,
						"sha256": sha256,
					}),
				},
				source_bytes: None,
				media: Box::new(ToolMedia {
					reference: MediaReference {
						selection: ModelMedia::ScratchImage(ScratchImageSelection {
							scratch_path: path.clone(),
							expected_digest: sha256,
						}),
						name: path,
						audio: false,
						unavailable: false,
						format: Some("image/png".into()),
					},
					part,
				}),
			})
		}
		async fn reconcile(
			&self,
			outside: &mut OutsideTx,
			invocation: Invocation,
		) -> Result<ToolOutcome> {
			self.invoke(outside, invocation).await
		}
		async fn resolve_media(
			&self,
			_: &mut OutsideTx,
			_: RunAuthority,
			_: &MediaReference,
		) -> Result<Option<ContentPart>> {
			self.resolved_calls.fetch_add(1, Ordering::SeqCst);
			Ok(Some(encoded_png().0))
		}
		async fn take_turn(&self, _: &mut OutsideTx, _: acp::Turn) -> Result<()> {
			unreachable!()
		}
	}

	OutsideTx::test_root(async |outside| {
		let now = Utc::now();
		let (mut state, leased) = participants(1, now);
		// Ensure the registered model supports image input.
		if let Some(model) = Arc::make_mut(&mut state.registry)
			.models
			.values_mut()
			.next()
		{
			model.definition.modalities = vec!["text".into(), "image".into()];
		}
		state.leave(leased[0], Leave::Yield, now).unwrap();
		let space = ScratchSpace {
			workspace_id: leased[0].workspace_id,
			task_id: leased[0].task_id,
			run_id: leased[0].run_id,
		};
		let repo = Arc::new(MemoryRepository::new(state));
		let model = Arc::new(Transport::default());
		let runtime = Arc::new(ImageRuntime {
			model: model.clone(),
			resolved_calls: AtomicU64::new(0),
		});
		let storage = Arc::new(Storage::default());
		let (_drain, rx) = watch::channel(false);

		// Steps per slot = 2 -> turn 1 calls file_read(as:"image") and yields before turn 2,
		// so a fresh Worker proves cross-lease `resolve_media` attachment as well!
		let worker1 = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage.clone(),
				Arc::new(NoopExecutionPods),
				Settings {
					worker_id: "w1".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 2.try_into().unwrap(),
				},
				rx.clone(),
			)
			.unwrap(),
		);
		model.reply(
			vec![call(
				"file_read",
				json!({"path": "slide-1.png", "as": "image"}),
			)],
			"",
		);
		model.reply(vec![call("retire", json!({}))], "");
		assert_eq!(
			worker1
				.execute(outside, space, watch::channel(None).1)
				.await
				.unwrap(),
			Some(RunPhase::Ready)
		);

		let worker2 = Arc::new(
			Worker::new(
				repo.clone(),
				runtime.clone(),
				storage,
				Arc::new(NoopExecutionPods),
				Settings {
					worker_id: "w2".into(),
					lease: Duration::from_secs(30),
					steps_per_slot: 4.try_into().unwrap(),
				},
				rx,
			)
			.unwrap(),
		);
		assert_eq!(
			worker2
				.execute(outside, space, watch::channel(None).1)
				.await
				.unwrap(),
			Some(RunPhase::Retired)
		);

		let prompts = model.prompts.lock().unwrap();
		assert_eq!(prompts.len(), 2);
		assert!(prompts[0].content_parts.is_empty());
		assert_eq!(prompts[1].content_parts.len(), 1);
		assert_eq!(prompts[1].media_anchors.len(), 1);
		assert!(
			runtime.resolved_calls.load(Ordering::SeqCst) >= 1,
			"fresh Worker must re-resolve anchored image across lease handoff"
		);
		match &prompts[1].content_parts[0] {
			ContentPart::EncodedImage {
				media_type,
				size,
				base64,
				..
			} => {
				assert_eq!(media_type, "image/png");
				assert_eq!(*size, TINY_PNG.len());
				assert!(!base64.is_empty());
			}
			other => panic!("expected EncodedImage, got {other:?}"),
		}
		// Wire serializer must frame the attached EncodedImage as a valid data:image/png URL.
		let body = wire::build_chat_wire_body(
			&prompts[1],
			&wire::ChatWireControls {
				model: "vision",
				salt: None,
				is_openrouter: false,
				reasoning_effort: None,
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: false,
			},
		)
		.unwrap();
		assert!(
			!body.is_text_only(),
			"wire body must carry a MediaBase64 slot for the attached PNG"
		);

		// RunActivity records the image inspection call clearly for AC8 verification.
		let snapshot = repo.snapshot();
		let read_activity = snapshot.tasks[&space.task_id]
			.activities
			.iter()
			.find(|a| a.label == "file_read")
			.expect("file_read activity");
		assert_eq!(read_activity.status.as_deref(), Some("done"));
		assert_eq!(read_activity.payload["as"], "image");
		assert_eq!(read_activity.payload["path"], "slide-1.png");
		assert_eq!(read_activity.payload["media_type"], "image/png");
		assert_eq!(read_activity.payload["width"], 1);
		assert_eq!(read_activity.payload["height"], 1);
	})
	.await;
}
