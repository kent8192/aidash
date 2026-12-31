//! Exercise committed wakeups, missed signals and zero-Worker activation at the wire boundaries.
use super::{CandidateTarget, Cursor};
use crate::{
	Store,
	database::test_root,
	tasks_db::signals::Publisher,
	testing::{connect, hire, in_tenant, workspace},
};
use aidash_application::{
	self as app, OutsideTx,
	ports::{InferenceProgressSink, ModelProvider, NoProgress, WorkspaceRepository},
	registry::INFERENCE,
};
use aidash_domain::{
	AgentEngine, BoardEntryKind, NoticePriority, RunAuthority, TaskId, TaskRun, WorkspaceId,
	budgets::Payment,
	duties::{Definition, Schedule, Trigger},
	external_agent::Harness,
	identity::Principal,
	ids::{AttemptId, IdentityId},
	message::NewMessage,
	provider::{
		ModelRequest, ModelResponse,
		usage::{ProviderCost, ReportedUsage, UsageOutcome},
	},
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use aidash_harness::{Binding, Invocation, Runtime, Settings, ToolOutcome, Worker, acp};
use aidash_integrations::nats::{SignalBus, SignalRole, SignalScope, WakeEvent};
use aidash_test_infra::nats::CertifiedNats;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Duration;
use http_body_util::{BodyExt, Full};
use hyper::{Request, body::Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{sync::Arc, time::Duration as Wall};
use tokio::{
	net::{TcpListener, TcpStream},
	sync::{Notify, mpsc, oneshot, watch},
	task::JoinHandle,
	time::timeout,
};
use uuid::Uuid;

const LIMIT: Wall = Wall::from_secs(15);

struct Bus {
	signals: SignalBus,
	events: mpsc::Receiver<WakeEvent>,
	driver: JoinHandle<()>,
}

impl Bus {
	async fn start(broker: &CertifiedNats, role: SignalRole) -> Self {
		let scope = SignalScope::new("aidash://gates", "local", "default").unwrap();
		let url = broker.url(if role == SignalRole::Worker {
			"worker"
		} else {
			"server"
		});
		let (signals, mut events, driver) = SignalBus::new(&url, scope, role).unwrap();
		let driver = tokio::spawn(driver.run());
		assert_eq!(
			timeout(LIMIT, events.recv()).await.unwrap(),
			Some(WakeEvent::RecheckPostgres)
		);
		Self {
			signals,
			events,
			driver,
		}
	}
	async fn receive(&mut self) -> WakeEvent {
		timeout(LIMIT, self.events.recv()).await.unwrap().unwrap()
	}
	async fn stop(self) {
		drop(self.signals);
		timeout(LIMIT, self.driver).await.unwrap().unwrap();
	}
}

async fn begin(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	requester: IdentityId,
	agent: &AgentRef,
	runs: u16,
) -> TaskId {
	let agent = agent.clone();
	store
		.transact(outside, ws, |state, now| {
			let new = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester,
				title: "Read reports".into(),
				goal: GoalText::parse("Find the main results.")?,
				limits: TaskLimits {
					initial_participants: runs,
					max_concurrency: runs,
					..Default::default()
				},
				duty_event_id: None,
			};
			state.start_task(new, &[agent], now)
		})
		.await
		.unwrap()
}

async fn visitor(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
) -> AgentRef {
	let connection = Uuid::new_v4().into();
	connect(
		store,
		outside,
		ws,
		connection,
		"api.anthropic.com",
		INFERENCE,
	)
	.await;
	in_tenant(store, outside, ws, |state, now| {
		state.register_agent(
			person,
			NewSpecialist {
				agent: AgentRef {
					agent_id: "visitor".into(),
					agent_version: "1.0.0".into(),
				},
				name: "Visitor".into(),
				instructions: "Compare the editions.".into(),
				engine: AgentEngine::ExternalAcp {
					harness: Harness::ClaudeCode,
					model: None,
					connection_id: Some(connection),
				},
				uses: Default::default(),
			},
			now,
		)
	})
	.await
}

// A real Worker owns the cancellation decision. These two adapters hold inference
// open until cancellation or until the test supplies the final answer.
struct Inference {
	prompt: String,
	finish: oneshot::Sender<()>,
}

struct Model(mpsc::UnboundedSender<Inference>);
impl Model {
	fn start(&self, prompt: String) -> oneshot::Receiver<()> {
		let (finish, finished) = oneshot::channel();
		self.0.send(Inference { prompt, finish }).unwrap();
		finished
	}
}
fn usage() -> ReportedUsage {
	ReportedUsage {
		input_tokens: Some(10),
		output_tokens: Some(5),
		cost: Some(ProviderCost {
			nanocredits: 7,
			upstream_nanocredits: None,
		}),
		..Default::default()
	}
}

#[async_trait]
impl ModelProvider for Model {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		request: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> app::Result<ModelResponse> {
		self.start(serde_json::to_string(&request.context).unwrap())
			.await
			.unwrap();
		Ok(ModelResponse {
			text: "Checked.".into(),
			reported: usage(),
			usage_complete: true,
			..Default::default()
		})
	}
}

struct Engine {
	store: Store,
	model: Arc<Model>,
	cancel: Notify,
}

#[async_trait]
impl Runtime for Engine {
	fn free_slots(&self) -> u64 {
		0
	}
	async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> app::Result<Binding> {
		Ok(Binding {
			route: app::coordination::InferenceRoute {
				model: "Local".into(),
				connection_id: None,
			},
			instructions: "Check the report.".into(),
			input_format: Default::default(),
			max_output_tokens: None,
			tools: vec![],
			provider: self.model.clone(),
			progress: Arc::new(NoProgress),
		})
	}
	async fn invoke(&self, _: &mut OutsideTx, _: Invocation) -> app::Result<ToolOutcome> {
		panic!("no tool requested")
	}
	async fn reconcile(&self, _: &mut OutsideTx, _: Invocation) -> app::Result<ToolOutcome> {
		panic!("no external effect")
	}
	async fn take_turn(&self, outside: &mut OutsideTx, turn: acp::Turn) -> app::Result<()> {
		let (auth, op) = (turn.authority, turn.operation);
		let attempt = Uuid::new_v4().into();
		acp::admit_request(outside, &self.store, auth, op, Some(attempt)).await?;
		let finish = self.model.start(turn.prompt);
		let cancelled = tokio::select! {
			result = finish => { result.unwrap(); false },
			_ = self.cancel.notified() => true,
		};
		for _ in 0..2 {
			acp::settle_request(
				outside,
				&self.store,
				auth,
				attempt,
				UsageOutcome::Completed(usage()),
			)
			.await?;
		}
		acp::complete(
			outside,
			&self.store,
			auth,
			op,
			acp::Completion {
				reply: acp::Report {
					outcome: acp::Outcome::Stopped {
						reason: if cancelled { "cancelled" } else { "end_turn" }.into(),
					},
					model: None,
					session: Some("reports".into()),
					prompt_queued: Some(true),
					final_text: (!cancelled).then(|| "Checked.".into()),
				},
				write_back_failed: vec![],
			},
		)
		.await
	}
	async fn cancel_turn(
		&self,
		_: &mut OutsideTx,
		auth: RunAuthority,
		intent: acp::UrgentCancel,
	) -> app::Result<bool> {
		assert_eq!(auth.generation, intent.generation);
		self.cancel.notify_one();
		Ok(true)
	}
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Delivery {
	Normal,
	Missed,
	Outage,
}

fn check_attempts(
	state: &app::coordination::WorkspaceState,
	auth: RunAuthority,
	external: bool,
	started: usize,
	settled: usize,
) {
	let rows = &state.reservations;
	assert!(rows.values().all(|r| (
		r.tenant_id,
		r.workspace_id,
		r.task_id,
		r.run_id,
		r.execution_generation
	) == (
		state.tenant.id,
		auth.workspace_id,
		auth.task_id,
		auth.run_id,
		auth.generation
	)));
	let count = |payment| rows.values().filter(|r| r.payment == payment).count();
	if external {
		// The turn is a separate reservation. Only its gateway request costs seven nanocredits.
		assert_eq!(count(Payment::PerRequest), started);
		assert_eq!(count(Payment::Metered), started);
		assert_eq!(rows.len(), 2 * started);
		assert_eq!(
			rows.values()
				.filter_map(|r| r.actual_nanocredits)
				.sum::<i64>(),
			settled as i64 * 7
		);
	} else {
		assert_eq!(count(Payment::Included), started);
		assert_eq!(rows.len(), started);
	}
}

async fn interrupt(external: bool) {
	let (_db, mut store, ws, owner) = workspace().await;
	let broker = CertifiedNats::start(CertifiedNats::default_config(), false).await;
	let mut bus = Bus::start(&broker, SignalRole::Worker).await;
	let publisher = Bus::start(&broker, SignalRole::Server).await;
	let (started, mut calls) = mpsc::unbounded_channel();
	let worker = Arc::new(
		Worker::new(
			Arc::new(store.clone()),
			Arc::new(Engine {
				store: store.clone(),
				model: Arc::new(Model(started)),
				cancel: Notify::new(),
			}),
			Arc::new(store.clone()),
			Settings {
				worker_id: "receiver".into(),
				lease: Wall::from_secs(60),
				steps_per_slot: std::num::NonZeroU16::MIN,
			},
			watch::channel(false).1,
		)
		.unwrap(),
	);
	let (auth, start) = test_root(async |outside| {
		let agent = if external {
			visitor(&store, outside, ws, owner).await
		} else {
			hire(&store, outside, ws, "reader", "Check the report.").await
		};
		let task = begin(&store, outside, ws, owner, &agent, 1).await;
		worker
			.acquire_task_next(outside, ws, task)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	bus.signals.set_active_runs([auth.run_id.get()]);
	assert_eq!(bus.receive().await, WakeEvent::RecheckPostgres);
	let (news, rx) = watch::channel(0);
	let execution = tokio::spawn(async move {
		test_root(async |outside| {
			worker
				.execute_acquired(outside, auth, start, watch::channel(None).1, rx)
				.await
		})
		.await
		.unwrap()
	});
	let mut inference = timeout(LIMIT, calls.recv()).await.unwrap().unwrap();
	for (index, delivery) in [Delivery::Normal, Delivery::Missed, Delivery::Outage]
		.into_iter()
		.enumerate()
	{
		if delivery == Delivery::Outage {
			broker.container.stop().await.unwrap();
		}
		// Omitting the post-commit publisher loses just this hint on an otherwise healthy bus.
		store.signals = if delivery == Delivery::Missed {
			None
		} else {
			Some(Arc::new(Publisher(publisher.signals.clone())))
		};
		let count = (index + 1) as u64;
		let body = format!("Check edition {count:03}");
		let id = Uuid::new_v4();
		let task = auth.task_id;
		test_root(async |outside| {
			store
				.transact_task(outside, ws, task, |s, now| {
					s.post_person(
						owner,
						task,
						NewMessage {
							id: id.into(),
							recipient_run_ids: vec![auth.run_id],
							priority: NoticePriority::Urgent,
							reason: Some("changed input".into()),
							task_seq: 0,
							reply_to: None,
							board_kind: None,
							body: body.clone(),
							artifact_refs: vec![],
						},
						now,
					)?;
					Ok(())
				})
				.await
				.unwrap()
		})
		.await;
		if delivery == Delivery::Normal {
			let WakeEvent::RunNews(hint) = bus.receive().await else {
				panic!("expected directed news")
			};
			assert_eq!(
				(hint.workspace_id, hint.task_id, hint.run_id),
				(ws.get(), task.get(), auth.run_id.get())
			);
			news.send(count).unwrap();
		}
		timeout(LIMIT, inference.finish.closed())
			.await
			.expect("inference did not cancel");
		inference = timeout(LIMIT, calls.recv())
			.await
			.unwrap()
			.expect("same Run resumes");
		assert!(
			inference.prompt.contains(&body),
			"missing {body} after {delivery:?}"
		);
		test_root(async |outside| {
			store
				.read_task(outside, ws, task, |s, now| {
					s.admit(auth, now)?;
					let t = s.task(task)?;
					let inbox = &t.inboxes[&auth.run_id];
					assert!(inbox.unread.is_empty());
					assert_eq!(inbox.interruptions.len(), index + 1);
					assert_eq!(inbox.presented.len(), index + 1);
					let n = inbox
						.presented
						.iter()
						.find(|n| n.kind.message_id() == Some(id.into()))
						.unwrap();
					assert!(n.interrupted_at.is_some() && n.presented_at.is_some());
					assert_eq!(n.priority, NoticePriority::Urgent);
					assert!(t.operations.is_empty());
					check_attempts(s, auth, external, index + 2, index + 1);
					Ok(())
				})
				.await
				.unwrap()
		})
		.await;
	}
	if external {
		test_root(async |outside| {
			store
				.workspace_tx(outside, ws, async |tx| {
					let activities = crate::models::RunActivities::rows(tx, ws.get()).await?;
					assert_eq!(
						activities
							.iter()
							.filter(|r| r.payload.get("urgent_cancel").is_some())
							.count(),
						3
					);
					assert!(
						activities
							.iter()
							.all(|r| r.payload.get("deferred_urgent_count").is_none())
					);
					Ok(())
				})
				.await
				.unwrap();
		})
		.await;
	}
	inference.finish.send(()).unwrap();
	timeout(LIMIT, execution).await.unwrap().unwrap();
	test_root(async |outside| {
		store
			.read_task(outside, ws, auth.task_id, |s, _| {
				check_attempts(s, auth, external, 4, 4);
				assert!(s.task(auth.task_id)?.operations.is_empty());
				assert!(
					s.task(auth.task_id)?.inboxes[&auth.run_id]
						.unread
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
	store.signals = None;
	bus.stop().await;
	publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_inference_resumes_with_each_notice_even_after_signal_loss() {
	interrupt(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_acp_gateway_resumes_once_and_charges_each_receipt_once() {
	interrupt(true).await;
}

// Answer only when every acquired Run is in inference, as in the large burst.
struct Questions(tokio::sync::Barrier);

#[async_trait]
impl ModelProvider for Questions {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		request: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> app::Result<ModelResponse> {
		let run = request.routing_run.unwrap();
		self.0.wait().await;
		Ok(ModelResponse {
			text: format!("Verify report {run}?"),
			usage_complete: true,
			..Default::default()
		})
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_worker_acquires_the_signalled_task_and_participants_post_together() {
	let (db, mut store, ws, owner) = workspace().await;
	let broker = CertifiedNats::start(CertifiedNats::default_config(), false).await;
	let mut bus = Bus::start(&broker, SignalRole::Worker).await;
	let publisher = Bus::start(&broker, SignalRole::Server).await;
	bus.signals.set_free_slots(4);
	assert_eq!(bus.receive().await, WakeEvent::RecheckPostgres);
	let worker = crate::worker::single(&store, watch::channel(false).1).unwrap();
	let agent =
		test_root(async |outside| hire(&store, outside, ws, "reader", "Compare reports.").await)
			.await;
	store.signals = Some(Arc::new(Publisher(publisher.signals.clone())));
	let other = db.workspace("neighbour").await;
	let sibling = db.workspace_in("shared", "other").await;
	let (task, acquired) = test_root(async |outside| {
		let task = begin(&store, outside, ws, owner, &agent, 4).await;
		let WakeEvent::WorkReady(hint) = bus.receive().await else {
			panic!("expected ready work")
		};
		assert_eq!((hint.workspace_id, hint.task_id), (ws.get(), task.get()));
		let page = store
			.work_candidates(outside, Cursor::default(), Some((ws, task)))
			.await
			.unwrap();
		assert_eq!(page.candidates.len(), 1);
		let row = page.candidates[0];
		assert_eq!(
			(
				row.tenant.get(),
				row.workspace,
				row.target,
				row.units.ready_runs
			),
			(hint.tenant_id, ws, CandidateTarget::Task(task), 4)
		);
		for scope in [other, sibling] {
			let wrong = WorkspaceId::from(scope.workspace().unwrap());
			let foreign = store
				.work_candidates(outside, Cursor::default(), Some((wrong, task)))
				.await
				.unwrap();
			assert!(foreign.candidates.is_empty());
		}
		let mut acquired = Vec::new();
		for _ in 0..4 {
			let (auth, _) = worker
				.acquire_task_next(outside, ws, task)
				.await
				.unwrap()
				.unwrap();
			acquired.push(auth);
		}
		(task, acquired)
	})
	.await;
	let mut jobs = tokio::task::JoinSet::new();
	let model = Arc::new(Questions(tokio::sync::Barrier::new(acquired.len())));
	for auth in acquired {
		let (store, model) = (store.clone(), model.clone());
		jobs.spawn(async move {
			test_root(async |outside| {
				let request = ModelRequest {
					routing_run: Some(auth.run_id.get()),
					..Default::default()
				};
				let started = tokio::time::Instant::now();
				let reply = model.infer(outside, request, &NoProgress).await.unwrap();
				let answered = tokio::time::Instant::now();
				let message = NewMessage {
					id: Uuid::new_v4().into(),
					recipient_run_ids: vec![],
					priority: NoticePriority::Normal,
					reason: None,
					task_seq: 0,
					reply_to: None,
					board_kind: Some(BoardEntryKind::Question),
					body: reply.text,
					artifact_refs: vec![],
				};

				store
					.transact_task(outside, ws, task, |state, now| {
						state.post_run(auth, message, now)
					})
					.await
					.unwrap();
				(auth, started, answered)
			})
			.await
		});
	}
	let results = timeout(LIMIT, jobs.join_all()).await.unwrap();
	let last_start = results.iter().map(|(_, started, _)| started).max().unwrap();
	assert!(results.iter().all(|(_, _, answered)| last_start < answered));
	test_root(async |outside| {
		store
			.transact_task(outside, ws, task, |state, now| {
				let t = state.task(task)?;
				assert_eq!(t.messages.len(), 4);
				for &(auth, _, _) in &results {
					let msg = t
						.messages
						.iter()
						.find(|m| m.author == aidash_domain::message::Author::Run(auth.run_id))
						.unwrap();
					assert_eq!(msg.body, format!("Verify report {}?", auth.run_id.get()));
				}
				assert!(t.operations.is_empty() && state.reservations.is_empty());
				for &(auth, _, _) in &results {
					state.begin_notice_turn(auth, None, now)?;
					let shown = state.turn(auth, now)?.unwrap();
					assert!(shown.notices.is_empty());
					assert_eq!(shown.board.unwrap().by_kind[&BoardEntryKind::Question], 3);
					assert!(state.turn(auth, now)?.is_none());
				}
				Ok(())
			})
			.await
			.unwrap();
		store
			.workspace_tx(outside, ws, async |tx| {
				assert!(
					crate::models::RunNotices::rows(tx, ws.get())
						.await?
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
		let d = store.worker_demand(outside).await.unwrap();
		assert_eq!((d.ready_runs, d.active_runs), (0, 4));
	})
	.await;
	store.signals = None;
	bus.stop().await;
	publisher.stop().await;
}

async fn active(stream: &mut Incoming) -> bool {
	let frame = timeout(LIMIT, stream.frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	// externalscaler.proto encodes false as an empty message and true as field 1.
	match &frame[..] {
		[0, 0, 0, 0, 0] => false,
		[0, 0, 0, 0, 2, 8, 1] => true,
		_ => panic!("unexpected StreamIsActive frame {frame:?}"),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_workers_pushes_on_commit_and_on_a_silent_duty_deadline() {
	let (_db, mut store, ws, owner) = workspace().await;
	let broker = CertifiedNats::start(CertifiedNats::default_config(), false).await;
	let bus = Bus::start(&broker, SignalRole::Server).await;
	store.signals = Some(Arc::new(Publisher(bus.signals.clone())));
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (shutdown, stop) = watch::channel(false);
	let service = tokio::spawn(crate::scaling::serve(
		store.clone(),
		Some(listener),
		Some(bus.events),
		stop,
	));
	let socket = TcpStream::connect(address).await.unwrap();
	let (mut client, connection) =
		hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
			.await
			.unwrap();
	let driver = tokio::spawn(connection);
	let request = Request::post("http://localhost/externalscaler.ExternalScaler/StreamIsActive")
		.header("content-type", "application/grpc")
		.header("te", "trailers")
		.body(Full::new(Bytes::from_static(&[0; 5])))
		.unwrap();
	let response = client.send_request(request).await.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()["content-type"], "application/grpc");
	let mut stream = response.into_body();
	assert!(!active(&mut stream).await);
	test_root(async |outside| {
		for future in [false, true] {
			let (id, due) = store
				.transact(outside, ws, |state, now| {
					let scheduled = if future {
						now + Duration::milliseconds(650)
					} else {
						now - Duration::seconds(1)
					};
					let earlier = scheduled - Duration::seconds(60);
					let definition = Definition {
						title: "Scheduled report".into(),
						goal: GoalText::parse("Check the report.")?,
						trigger: Trigger::Schedule(Schedule::Interval { every_seconds: 60 }),
						input: Default::default(),
						connection_id: None,
						poll_script_tool_id: None,
						filter_script_tool_id: None,
						coalesce_by_key: false,
						initial_participants: 1,
					};
					let id =
						state.draft_duty(Principal::Person(owner), definition.clone(), earlier)?;
					state.enable_duty(owner, id, &definition, earlier)?;
					Ok((id, state.duties.duties[&id].next_due_at.unwrap()))
				})
				.await
				.unwrap();
			if future {
				assert_eq!(store.earliest_deadline(outside).await.unwrap(), Some(due));
			}
			assert!(active(&mut stream).await);

			assert_eq!(store.worker_demand(outside).await.unwrap().due_duties, 1);
			store
				.transact(outside, ws, |state, now| state.stop_duty(owner, id, now))
				.await
				.unwrap();
			assert!(!active(&mut stream).await);
		}
	})
	.await;
	drop(stream);
	drop(client);
	shutdown.send_replace(true);
	service.await.unwrap().unwrap();
	let _ = driver.await;
	drop(store);
	drop(bus.signals);
	timeout(LIMIT, bus.driver).await.unwrap().unwrap();
}
