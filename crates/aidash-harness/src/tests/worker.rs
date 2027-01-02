//! What a Worker does when a step cannot go on, and what its log says about each step.
use super::*;
use aidash_application::{
	coordination::worker_demand,
	ports::WorkerScan,
	recovery::{DependencyWait, ProviderAdmissionWait, ProviderThrottle},
	tenants::change_tenant,
};
use aidash_domain::{
	judgment::MAX_JUDGE_DISPATCHES, plan_connections::Failure, scaling::SlotFacts,
	tool::AdmissionRefusal,
};
use rstest::rstest;
use std::sync::Once;

/// An [`Environment`] in which one thing goes otherwise.
#[derive(Default)]
struct Odd {
	inner: Arc<Environment>,
	/// Why the first binding fails.
	unbound: Mutex<Option<Error>>,
	provider: Option<Arc<dyn ModelProvider>>,
	refuses_tools: bool,
}
#[async_trait]
impl Runtime for Odd {
	fn free_slots(&self) -> u64 {
		self.inner.free_slots()
	}
	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> Result<Binding> {
		let unbound = self.unbound.lock().unwrap().take();
		if let Some(error) = unbound {
			return Err(error);
		}
		let mut binding = self.inner.bind(outside, run, attempt).await?;
		if let Some(provider) = &self.provider {
			binding.provider = provider.clone();
		}
		Ok(binding)
	}
	async fn invoke(&self, outside: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		if self.refuses_tools {
			return Err(Error::ToolRefused(Box::new(
				AdmissionRefusal::NotBound.into(),
			)));
		}
		self.inner.invoke(outside, invocation).await
	}
	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> Result<ToolOutcome> {
		self.inner.reconcile(outside, invocation).await
	}
	async fn take_turn(&self, outside: &mut OutsideTx, turn: acp::Turn) -> Result<()> {
		self.inner.take_turn(outside, turn).await
	}
}

/// A provider whose gate is closed the first time.
struct Closed {
	refusal: Mutex<Option<Error>>,
	model: Arc<Transport>,
}
#[async_trait]
impl ModelProvider for Closed {
	async fn admit(&self, _: &mut OutsideTx, _: &mut PlanRetry) -> Result<()> {
		let refusal = self.refusal.lock().unwrap().take();
		refusal.map_or(Ok(()), Err)
	}
	async fn infer(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		self.model.infer(outside, request, progress).await
	}
}

type Change = Box<dyn Fn(&mut WorkspaceState, DateTime<Utc>) -> Result<()> + Send + Sync>;

/// A provider during whose call something happens in the Workspace.
struct Meanwhile {
	repo: Arc<MemoryRepository>,
	space: ScratchSpace,
	takes: chrono::Duration,
	change: Change,
	model: Arc<Transport>,
}
#[async_trait]
impl ModelProvider for Meanwhile {
	async fn infer(
		&self,
		outside: &mut OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		let begun = self.repo.snapshot().workspace.created_at;
		self.repo.set_time(begun + self.takes);
		self.repo
			.transact(outside, self.space.workspace_id, |state, now| {
				(self.change)(state, now)?;
				Ok(())
			})
			.await?;
		self.model.infer(outside, request, progress).await
	}
}

impl Fixture {
	fn odd(&self) -> Odd {
		Odd {
			inner: self.runtime.clone(),
			..Default::default()
		}
	}

	/// The provider refuses the first call before it is sent.
	fn closed(&self, refusal: Error) -> Odd {
		let provider = Closed {
			refusal: Mutex::new(Some(refusal)),
			model: self.runtime.model.clone(),
		};
		Odd {
			provider: Some(Arc::new(provider)),
			..self.odd()
		}
	}

	/// Each model call takes this long, and `change` happens before its answer.
	fn meanwhile(
		&self,
		takes: chrono::Duration,
		change: impl Fn(&mut WorkspaceState, DateTime<Utc>) -> Result<()> + Send + Sync + 'static,
	) -> Odd {
		let provider = Meanwhile {
			repo: self.repo.clone(),
			space: self.space,
			takes,
			change: Box::new(change),
			model: self.runtime.model.clone(),
		};
		Odd {
			provider: Some(Arc::new(provider)),
			..self.odd()
		}
	}

	/// The same Worker over another environment.
	fn over(mut self, runtime: Odd) -> Self {
		let settings = Settings {
			worker_id: "reader".into(),
			lease: Duration::from_secs(30),
			steps_per_slot: 4.try_into().unwrap(),
		};
		let worker = Worker::new(
			self.repo.clone(),
			Arc::new(runtime),
			self.storage.clone(),
			Arc::new(crate::NoopExecutionPods),
			settings,
			self.drain.subscribe(),
		);
		self.worker = Arc::new(worker.unwrap());
		self
	}

	fn prompts(&self) -> usize {
		self.runtime.model.prompts.lock().unwrap().len()
	}

	fn task_run(&self) -> TaskRun {
		self.repo.snapshot().tasks[&self.space.task_id].runs[&self.space.run_id].clone()
	}

	/// How many waits are over this many seconds after the Workspace was opened.
	async fn released_after(&self, outside: &mut OutsideTx, seconds: i64) -> u64 {
		let begun = self.repo.snapshot().workspace.created_at;
		self.repo
			.set_time(begun + chrono::Duration::seconds(seconds));
		let slots = SlotFacts {
			effective_ready: 0,
			most: 2,
		};
		worker_demand(self.repo.demand(outside).await.unwrap(), slots).released_waits
	}

	/// Hand in an answer, so that a Goal judge is there.
	async fn submitted(&self, outside: &mut OutsideTx) -> ScratchSpace {
		let answer = json!({"goal_revision":1,"answer_text":"Page 3 is missing."});
		self.runtime.model.reply(
			vec![call("candidate_submit", answer), call("retire", json!({}))],
			"",
		);
		assert_eq!(
			self.run(outside, self.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let snapshot = self.repo.snapshot();
		let judge = snapshot.tasks[&self.space.task_id]
			.runs
			.values()
			.find(|run| run.role_kind == RunKind::GoalJudge)
			.unwrap();
		ScratchSpace {
			run_id: judge.id,
			..self.space
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
	Bind,
	Admit,
	Infer,
}

fn no_key(_: DateTime<Utc>) -> Error {
	Error::ProviderUnbound {
		provider: "openrouter".into(),
	}
}

fn no_route(_: DateTime<Utc>) -> Error {
	Error::Unavailable("no route".into())
}

fn rests_for_45_seconds(now: DateTime<Utc>) -> Error {
	Error::Port(Box::new(ProviderAdmissionWait(DependencyWait {
		service: "openrouter".into(),
		reason: "an outage".into(),
		asked: None,
		outage_id: None,
		probes: false,
		started_at: now,
		next_try: now + chrono::Duration::seconds(45),
	})))
}

fn plan_is_used_up(_: DateTime<Utc>) -> Error {
	Error::Plan(Failure::UsageLimit)
}

fn throttled(_: DateTime<Utc>) -> Error {
	Error::Port(Box::new(ProviderThrottle {
		status: 429,
		retry_after: None,
		reason: "busy".into(),
	}))
}

fn unreadable(_: DateTime<Utc>) -> Error {
	Error::Invalid("unreadable answer".into())
}

/// Only a call that left is written down as one that may cost something.
#[rstest]
#[case::without_a_key(At::Bind, no_key, 60)]
#[case::without_a_route(At::Bind, no_route, 30)]
#[case::during_an_outage(At::Admit, rests_for_45_seconds, 45)]
#[case::with_a_plan_that_is_used_up(At::Admit, plan_is_used_up, 30)]
#[case::when_throttled_without_a_time(At::Infer, throttled, 30)]
#[case::after_an_unreadable_answer(At::Infer, unreadable, 30)]
#[tokio::test]
async fn a_run_waits_as_long_as_what_kept_its_model_from_answering_says(
	#[case] at: At,
	#[case] error: fn(DateTime<Utc>) -> Error,
	#[case] waits: i64,
) {
	let fx = Fixture::new(4);
	let error = error(fx.repo.snapshot().workspace.created_at);
	let runtime = match at {
		At::Bind => Odd {
			unbound: Mutex::new(Some(error)),
			..fx.odd()
		},
		At::Admit => fx.closed(error),
		At::Infer => {
			fx.runtime
				.model
				.replies
				.lock()
				.unwrap()
				.push_back(Err(error));
			fx.odd()
		}
	};
	let fx = fx.over(runtime);
	OutsideTx::test_root(async |outside| {
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		let sent = usize::from(at == At::Infer);
		assert_eq!(fx.prompts(), sent);
		assert_eq!(fx.repo.snapshot().reservations.len(), sent);
		assert_eq!(fx.released_after(outside, waits - 1).await, 0);
		assert_eq!(fx.released_after(outside, waits).await, 1);
	})
	.await;
}

#[tokio::test]
async fn an_error_that_no_time_cures_is_given_back_before_anything_is_paid() {
	let fx = Fixture::new(4);
	let runtime = Odd {
		unbound: Mutex::new(Some(Error::Invalid("broken definition".into()))),
		..fx.odd()
	};
	let fx = fx.over(runtime);
	OutsideTx::test_root(async |outside| {
		let error = fx.run(outside, fx.space).await.unwrap_err();
		assert!(matches!(error, Error::Invalid(words) if words == "broken definition"));
		assert!(fx.repo.snapshot().reservations.is_empty());
		assert_eq!(fx.prompts(), 0);
	})
	.await;
}

/// A participant's Run would give this error back. Learning has time.
#[tokio::test]
async fn learning_waits_whatever_the_provider_says_and_goes_on_later() {
	use aidash_application::memory::Dreaming;
	let fx = Fixture::new(4);
	let runtime = fx.closed(Error::Invalid("no such model".into()));
	let fx = fx.over(runtime);
	OutsideTx::test_root(async |outside| {
		let task = fx.space.task_id;
		let run_id = fx
			.repo
			.transact(outside, fx.space.workspace_id, move |state, now| {
				state.workspace.dreaming_enabled = true;
				state.stop_task(task, state.tenant.owner_identity_id, now)?;
				let Dreaming::Started(run) = state.start_dreaming(task, now)? else {
					panic!("learning not scheduled")
				};
				Ok(run)
			})
			.await
			.unwrap();
		let space = ScratchSpace { run_id, ..fx.space };
		assert_eq!(
			fx.run(outside, space).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert!(fx.repo.snapshot().reservations.is_empty());

		let begun = fx.repo.snapshot().workspace.created_at;
		fx.repo.set_time(begun + chrono::Duration::seconds(30));
		let facts = json!({"facts":[{
			"title":"Review","text":"Find missing pages.",
			"kind":"world","learning":"fact","source":0
		}]});
		fx.runtime.model.reply(vec![], &facts.to_string());
		assert_eq!(
			fx.run(outside, space).await.unwrap(),
			Some(RunPhase::Completed)
		);
		assert_eq!(fx.repo.snapshot().memory.len(), 1);
	})
	.await;
}

#[tokio::test]
async fn a_judge_that_has_used_all_its_calls_fails_without_another_one() {
	let fx = Fixture::new(10);
	OutsideTx::test_root(async |outside| {
		let judge = fx.submitted(outside).await;
		fx.repo
			.transact(outside, judge.workspace_id, move |state, _| {
				state.task_mut(judge.task_id)?.judgments[0].dispatches = MAX_JUDGE_DISPATCHES;
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(
			fx.run(outside, judge).await.unwrap(),
			Some(RunPhase::Failed)
		);
		assert_eq!(fx.prompts(), 1, "the participant's own call");
		assert_eq!(fx.repo.snapshot().reservations.len(), 1);
	})
	.await;
}

#[tokio::test]
async fn a_judge_without_a_model_waits_until_one_is_enabled() {
	let fx = Fixture::new(10);
	OutsideTx::test_root(async |outside| {
		let judge = fx.submitted(outside).await;
		let tenant = fx.repo.snapshot().tenant.id;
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
		enable(outside, false).await;
		assert_eq!(
			fx.run(outside, judge).await.unwrap(),
			Some(RunPhase::WaitingForOperation)
		);
		assert_eq!(fx.prompts(), 1, "the participant's own call");
		assert_eq!(fx.released_after(outside, 86_400).await, 0);

		enable(outside, true).await;
		let verdict = r#"{"verdict":"accepted","reason":"Only page 3 is missing."}"#;
		fx.runtime.model.reply(vec![], verdict);
		assert_eq!(
			fx.run(outside, judge).await.unwrap(),
			Some(RunPhase::Completed)
		);
	})
	.await;
}

/// The first Worker pays for the answer it asked for and leaves the Run to the second.
#[tokio::test]
async fn an_answer_that_comes_after_a_takeover_is_paid_and_not_used() {
	let fx = Fixture::new(4);
	let space = fx.space;
	let runtime = fx.meanwhile(chrono::Duration::minutes(1), move |state, now| {
		let lease = chrono::Duration::seconds(30);
		state.acquire(space.task_id, space.run_id, "second", lease, now)?;
		Ok(())
	});
	let fx = fx.over(runtime);
	fx.runtime.model.reply(vec![call("retire", json!({}))], "");
	OutsideTx::test_root(async |outside| {
		let error = fx.run(outside, fx.space).await.unwrap_err();
		assert_eq!(
			error.to_string(),
			"Another execution of this Run has taken over, or its lease has run out."
		);
		let state = fx.repo.snapshot();
		let paid = state.reservations.values().next().unwrap();
		assert_eq!(paid.charge(), Charge::Known { nanocredits: 7 });
		let run = fx.task_run();
		assert_eq!(run.phase, RunPhase::Running);
		assert_eq!(run.lease_holder_worker_id.as_deref(), Some("second"));
	})
	.await;
}

#[tokio::test]
async fn a_task_that_is_stopped_during_a_model_call_ends_the_run_without_an_error() {
	let fx = Fixture::new(4);
	let space = fx.space;
	let runtime = fx.meanwhile(chrono::Duration::seconds(5), move |state, now| {
		state.stop_task(space.task_id, state.tenant.owner_identity_id, now)
	});
	let fx = fx.over(runtime);
	fx.runtime.model.reply(vec![call("retire", json!({}))], "");
	OutsideTx::test_root(async |outside| {
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Stopped)
		);
		let spent = fx.repo.snapshot().task_spending(space.task_id);
		assert_eq!((spent.spent_nanocredits, spent.unknown_cost_calls), (7, 0));
	})
	.await;
}

#[tokio::test]
async fn a_drain_during_a_step_leaves_the_next_one_to_another_worker() {
	let fx = Fixture::new(4);
	let drain = fx.drain.clone();
	let runtime = fx.meanwhile(chrono::Duration::zero(), move |_, _| {
		drain.send_replace(true);
		Ok(())
	});
	let fx = fx.over(runtime);
	let read = call("file_read", json!({"path":"source"}));
	fx.runtime.model.reply(vec![read], "");
	OutsideTx::test_root(async |outside| {
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Ready)
		);
		assert_eq!(fx.prompts(), 1);
		assert!(fx.runtime.invoked.lock().unwrap().is_empty());
		let left = fx.task_run();
		assert!(left.scratch_checkpoint_id.is_some());

		let (_stop, rx) = watch::channel(None);
		let next = fx
			.worker
			.execute_next(outside, fx.space.workspace_id, rx)
			.await
			.unwrap();
		assert_eq!(next, None);
		assert_eq!(fx.task_run(), left);
	})
	.await;
}

#[tokio::test]
async fn a_tool_that_the_runtime_refuses_is_answered_and_the_run_goes_on() {
	let fx = Fixture::new(4);
	let runtime = Odd {
		refuses_tools: true,
		..fx.odd()
	};
	let fx = fx.over(runtime);
	let model = &fx.runtime.model;
	model.reply(vec![call("file_read", json!({"path":"source"}))], "");
	model.reply(vec![call("retire", json!({}))], "");
	OutsideTx::test_root(async |outside| {
		assert_eq!(
			fx.run(outside, fx.space).await.unwrap(),
			Some(RunPhase::Retired)
		);
		let prompts = model.prompts.lock().unwrap();
		let ModelContext::Native(native) = &prompts[1].context else {
			panic!("expected Native request")
		};
		let answers: Vec<_> = native
			.history
			.iter()
			.filter_map(|message| match message {
				NativeMessage::Tool { envelope, .. } => Some(&envelope.content),
				_ => None,
			})
			.collect();
		assert_eq!(answers.len(), 1);
		assert_eq!(answers[0]["status"], "rejected");
		assert_eq!(answers[0]["error"]["code"], "tool_not_bound");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_worker_whose_lease_ran_out_gives_up_its_model_call() {
	let fx = Fixture::new(4);
	OutsideTx::test_root(async |outside| {
		let begun = fx.repo.snapshot().workspace.created_at;
		let (_stop, rx) = watch::channel(None);
		let run = fx.worker.execute(outside, fx.space, rx);
		let too_late = async {
			fx.runtime.model.started.notified().await;
			fx.repo.set_time(begun + chrono::Duration::minutes(1));
		};
		let (result, ()) = tokio::join!(run, too_late);
		assert_eq!(
			result.unwrap_err().to_string(),
			"Another execution of this Run has taken over, or its lease has run out."
		);
		let state = fx.repo.snapshot();
		let open = state.reservations.values().next().unwrap();
		assert_eq!(open.charge(), Charge::Pending, "it may still be answered");
	})
	.await;
}

/// 15 minutes without progress bring a warning, and 10 more end the Run.
#[tokio::test(start_paused = true)]
async fn a_run_that_makes_no_progress_loses_its_slot_after_25_minutes() {
	let fx = Fixture::new(4);
	OutsideTx::test_root(async |outside| {
		let begun = fx.repo.snapshot().workspace.created_at;
		let started = tokio::time::Instant::now();
		// The repository has the time of the Worker, a few seconds old.
		let clock = async {
			for seconds in (5_u32..).step_by(10) {
				tokio::time::sleep_until(started + Duration::from_secs(seconds.into())).await;
				fx.repo
					.set_time(begun + chrono::Duration::seconds(seconds.into()));
			}
		};
		let (_stop, rx) = watch::channel(None);
		let phase = tokio::select! {
			phase = fx.worker.execute(outside, fx.space, rx) => phase.unwrap(),
			() = clock => unreachable!("time goes on"),
		};
		assert_eq!(phase, Some(RunPhase::Retired));
		let minutes = started.elapsed().as_secs_f64() / 60.0;
		assert!((25.0..26.0).contains(&minutes), "{minutes}");
		assert_eq!(fx.prompts(), 1);
		assert!(fx.storage.purged.lock().unwrap().contains(&fx.space));
	})
	.await;
}

#[rstest]
#[case::without_a_name(
	" ",
	Duration::from_secs(30),
	"a Slot needs a Worker id and a renewable lease"
)]
#[case::without_time_to_renew(
	"reader",
	Duration::from_nanos(2),
	"a Slot needs a Worker id and a renewable lease"
)]
#[case::without_an_end("reader", Duration::MAX, "execution lease too long")]
fn a_worker_needs_a_name_and_a_lease_that_it_can_renew(
	#[case] worker_id: &str,
	#[case] lease: Duration,
	#[case] refusal: &str,
) {
	let fx = Fixture::new(1);
	let worker = Worker::new(
		fx.repo.clone(),
		fx.runtime.clone(),
		fx.storage.clone(),
		Arc::new(crate::NoopExecutionPods),
		Settings {
			worker_id: worker_id.into(),
			lease,
			steps_per_slot: 1.try_into().unwrap(),
		},
		fx.drain.subscribe(),
	);
	assert_eq!(worker.err().unwrap().to_string(), refusal);
}

/// What the Workers of one test log, on its own thread.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
	fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(bytes);
		Ok(bytes.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}
impl Log {
	fn start(&self) -> tracing::subscriber::DefaultGuard {
		// A line that another test reaches first stays off for good if nobody listens there.
		static LISTEN: Once = Once::new();
		LISTEN.call_once(|| {
			let everywhere = tracing_subscriber::fmt()
				.with_writer(std::io::sink)
				.finish();
			let _ = tracing::subscriber::set_global_default(everywhere);
		});
		let log = self.clone();
		let subscriber = tracing_subscriber::fmt()
			.with_ansi(false)
			.with_writer(move || log.clone())
			.finish();
		tracing::subscriber::set_default(subscriber)
	}

	/// The facts of each step that do not depend on the time.
	fn steps(&self) -> Vec<String> {
		const FACTS: [&str; 5] = [
			"step=",
			"outcome=",
			"model_calls=",
			"tool_calls=",
			"no_model_reason=",
		];
		String::from_utf8(self.0.lock().unwrap().clone())
			.unwrap()
			.lines()
			.filter(|line| line.contains("worker step timings"))
			.map(|line| {
				let facts = line
					.split_whitespace()
					.filter(|word| FACTS.iter().any(|fact| word.starts_with(fact)));
				facts.collect::<Vec<_>>().join(" ")
			})
			.collect()
	}
}

/// Whoever looks for lost time has to see which steps called no model, and why.
#[rstest]
#[case::a_tool_of_the_runtime(
	"file_read",
	r#"step=1 outcome="completed" model_calls=0 tool_calls=1 no_model_reason="tool_execution""#
)]
#[case::a_tool_that_it_does_not_have(
	"unknown",
	r#"step=1 outcome="completed" model_calls=0 tool_calls=0 no_model_reason="before_inference""#
)]
#[case::the_end_of_its_work(
	"retire",
	r#"step=1 outcome="released" model_calls=0 tool_calls=0 no_model_reason="released""#
)]
#[case::a_tool_that_breaks(
	"notify",
	r#"step=1 outcome="error" model_calls=0 tool_calls=1 no_model_reason="error""#
)]
#[tokio::test]
async fn the_log_says_what_each_step_spent_its_time_on(#[case] tool: &str, #[case] second: &str) {
	let log = Log::default();
	let _listening = log.start();
	let fx = Fixture::new(2);
	fx.runtime.model.reply(vec![call(tool, json!({}))], "");
	OutsideTx::test_root(async |outside| {
		let result = fx.run(outside, fx.space).await;
		assert_eq!(result.is_err(), tool == "notify");
	})
	.await;
	assert_eq!(
		log.steps(),
		[
			r#"step=0 outcome="completed" model_calls=1 tool_calls=0"#,
			second
		]
	);
}
