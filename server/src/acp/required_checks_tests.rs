use super::*;
use crate::{
	api_schema::conformance::{answers, conforms},
	database::{test_database::DatabaseFixture, test_root},
	identity::People,
	models::RunNotices,
	testing::{connect, hire, in_tenant, workspace},
};
use aidash_application::{
	ports::{InferenceProgressSink, ModelProvider},
	registry::INFERENCE,
};
use aidash_domain::{
	AgentEngine, BoardEntryKind, NoticeDeliveryState,
	NoticePriority::{High, Normal, Urgent},
	PeerWait, PeerWaitCondition as Condition, PeerWaitOutcome, PeerWaitRefusal, RunAlertKind,
	RunId, RunPhase, ScratchSpace, TaskId, TaskRun,
	external_agent::GATEWAY_HEADER,
	ids::{GoalRevision, IdentityId},
	message::{MessageRefusal, NewMessage},
	notice::NoticeException,
	provider::{ModelRequest, ModelResponse, ToolCall},
	refusal::WorkRefusal,
	task::{AgentRef, GoalText, NewTask, Stall, TaskLimits, specialist::NewSpecialist},
	tool::ReceiptRefusal,
	work_claims::{Acquisition, ClaimedResource},
};
use aidash_harness::{Binding, Invocation, Runtime, Settings, ToolOutcome, Worker, acp};
use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
use aidash_runner_protocol::task::{AcpStart, TaskRequest};
use async_trait::async_trait;
use chrono::Duration as Span;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use std::{collections::BTreeMap, num::NonZeroU16, sync::Mutex};
use tokio::{
	sync::{mpsc, oneshot, watch},
	task::JoinHandle,
	time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(30);
const LEASE: Span = Span::hours(1);

async fn api(store: &Store, headers: &http::HeaderMap, path: String, body: Option<Value>) -> Value {
	let request = crate::http::Request {
		method: if body.is_some() { "POST" } else { "GET" }.into(),
		path,
		headers: headers.clone(),
		query: Default::default(),
		body: body.map(|v| v.to_string()).unwrap_or_default().into(),
	};
	let reply = test_root(async |outside| {
		Box::pin(crate::http::dispatch(store, outside, &request))
			.await
			.unwrap()
	})
	.await;
	assert_eq!(reply.status, StatusCode::OK, "{}", request.path);
	let value = serde_json::from_slice(&reply.body).unwrap();
	answers(&request.method, &request.path, &value);
	value
}

struct Team {
	db: DatabaseFixture,
	store: Store,
	headers: http::HeaderMap,
	owner: IdentityId,
	ws: WorkspaceId,
	task: TaskId,
	runs: Vec<RunId>,
}

impl Team {
	async fn start(internal: u16, external: &[Harness]) -> Self {
		let (db, mut store, _, _) = workspace().await;
		if !external.is_empty() {
			store.runner = Some(Runner::with_gateway_only());
		}
		let people = People::start().await;
		let (owner, headers) =
			test_root(async |outside| people.sign_in(&mut store, outside, "requester").await).await;
		let tenant = api(
			&store,
			&headers,
			"/api/tenants".into(),
			Some(json!({"label":"Editions"})),
		)
		.await;
		let ws = serde_json::from_value(tenant["default_workspace"]["id"].clone()).unwrap();
		let task = Uuid::new_v4().into();
		let runs = test_root(async |outside| {
			let mut agents = Vec::new();
			if internal > 0 {
				let reader = hire(&store, outside, ws, "reader", "Compare the editions.").await;
				agents.push(reader);
			}
			for &harness in external {
				let host = match harness {
					Harness::ClaudeCode => "api.anthropic.com",
					Harness::Codex => "api.openai.com",
					Harness::Antigravity => "generativelanguage.googleapis.com",
				};
				let connection = Uuid::new_v4().into();
				connect(&store, outside, ws, connection, host, INFERENCE).await;
				let tenant_id = crate::testing::tenant_of(&store, outside, ws).await;
				let actor = crate::http::Actor {
					person: owner,
					subject: "requester".into(),
					email: None,
					run: None,
					script: None,
				};
				let secret_req = crate::http::Request {
					method: "POST".into(),
					path: String::new(),
					headers: Default::default(),
					body: json!({"credential": "test-vendor-key"}).to_string().into(),
					query: Default::default(),
				};
				let id_str = connection.to_string();
				let path = ["connections", id_str.as_str(), "secret"];
				crate::identity::handle(&store, outside, &actor, tenant_id, &path, &secret_req)
					.await
					.unwrap();
				let agent = in_tenant(&store, outside, ws, |tenant, now| {
					tenant.register_agent(
						owner,
						NewSpecialist {
							agent: AgentRef {
								agent_id: harness.to_string().replace('_', "-"),
								agent_version: "1.0.0".into(),
							},
							name: harness.to_string(),
							instructions: "Compare the editions.".into(),
							engine: AgentEngine::ExternalAcp {
								harness,
								model: None,
								connection_id: Some(connection),
							},
							uses: Default::default(),
						},
						now,
					)
				})
				.await;
				agents.push(agent);
			}
			let count = internal + u16::try_from(external.len()).unwrap();
			store
				.transact(outside, ws, |s, now| {
					s.start_task(
						NewTask {
							id: task,
							workspace_id: ws,
							requester: owner,
							title: "Compare editions".into(),
							goal: GoalText::parse("Check the index")?,
							duty_event_id: None,
							limits: TaskLimits {
								initial_participants: count,
								max_concurrency: count.max(8),
								..Default::default()
							},
						},
						&agents,
						now,
					)?;
					let mut runs: Vec<_> = s.task(task)?.runs.values().collect();
					runs.sort_by_key(|r| {
						agents
							.iter()
							.position(|a| a.agent_id == r.agent_id)
							.unwrap()
					});
					assert_eq!(runs.len(), usize::from(count));
					Ok(runs.into_iter().map(|r| r.id).collect())
				})
				.await
				.unwrap()
		})
		.await;
		Self {
			db,
			store,
			headers,
			owner,
			ws,
			task,
			runs,
		}
	}

	async fn change<T: Send + 'static>(
		&self,
		change: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Clone + Send,
	) -> T {
		test_root(async |outside| {
			self.store
				.transact_task(outside, self.ws, self.task, change)
				.await
				.unwrap()
		})
		.await
	}

	async fn acquire(&self, ids: &[RunId]) -> Vec<RunAuthority> {
		self.change(|s, now| {
			ids.iter()
				.map(|&id| s.acquire(self.task, id, "participant", LEASE, now))
				.collect()
		})
		.await
	}

	async fn rows(&self) -> Vec<RunNotices> {
		test_root(async |outside| {
			self.store
				.workspace_tx(outside, self.ws, async |tx| {
					RunNotices::rows(tx, self.ws.get()).await
				})
				.await
				.unwrap()
		})
		.await
	}

	async fn get(&self, path: &str, shape: &str) -> Value {
		let value = api(
			&self.store,
			&self.headers,
			format!("/api/workspaces/{}/{path}", self.ws),
			None,
		)
		.await;
		conforms(shape, &value);
		value
	}
}

fn message(body: impl Into<String>, targets: &[RunId]) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		body: body.into(),
		recipient_run_ids: targets.to_vec(),
		priority: Normal,
		reason: None,
		task_seq: 0,
		reply_to: None,
		board_kind: None,
		artifact_refs: vec![],
	}
}

fn urgent(body: impl Into<String>, target: RunId) -> NewMessage {
	NewMessage {
		priority: Urgent,
		reason: Some("source changed".into()),
		..message(body, &[target])
	}
}

fn refusal(error: app::Error) -> WorkRefusal {
	let app::Error::ToolRefused(reason) = error else {
		panic!("unexpected error: {error:?}")
	};
	let ReceiptRefusal::Work(reason) = *reason else {
		panic!("unexpected refusal: {reason:?}")
	};
	reason
}

#[tokio::test]
async fn questions_and_quoted_ids_never_follow_a_replacement() {
	let team = Team::start(3, &[]).await;
	let [sender, target, other] = team.acquire(&team.runs).await.try_into().unwrap();
	let task = team.task;
	let (direct, open) = team
		.change(|s, now| {
			let question = |body, recipients: &[RunId]| NewMessage {
				board_kind: Some(BoardEntryKind::Question),
				..message(body, recipients)
			};
			let direct = s.post_run(sender, question("Check page 7?", &[target.run_id]), now)?;
			let open = s.post_run(sender, question("Who has the index?", &[]), now)?;
			s.post_run(
				sender,
				message(format!("Quoted '@{}'", other.run_id), &[]),
				now,
			)?;
			Ok((direct.id, open.id))
		})
		.await;
	let rows = team.rows().await;
	assert_eq!(rows.len(), 1);
	assert_eq!(
		(rows[0].message_id, rows[0].run_id),
		(Some(direct.get()), target.run_id.get())
	);
	let replacement = team
		.change(|s, now| {
			assert_eq!(s.task(task)?.messages.len(), 3);
			assert_eq!(
				s.task(task)?
					.messages
					.iter()
					.filter(|m| m.id == open)
					.count(),
				1
			);
			assert!(!s.has_retirement_blocking_news(other, now)?);
			assert!(s.next_urgent(other, now)?.is_none());
			let indirect = s.turn(other, now)?.unwrap();
			assert!(indirect.notices.is_empty());
			assert_eq!(indirect.board.unwrap().latest_question_ids, [open, direct]);
			assert!(s.turn(other, now)?.is_none());
			let shown = s.turn(target, now)?.unwrap();
			assert_eq!(shown.notices.len(), 1);
			assert_eq!(shown.notices[0].priority, High);
			assert_eq!(shown.notices[0].kind.message_id(), Some(direct));
			assert_eq!(shown.board.unwrap().latest_question_ids, [open]);
			assert!(s.turn(target, now)?.is_none());
			s.redo_run(task, target.run_id, team.owner, now)
		})
		.await;
	team.change(|s, now| {
		let stale = message("For the old reader only", &[target.run_id]);
		assert_eq!(
			refusal(s.post_run(sender, stale, now).unwrap_err()),
			WorkRefusal::Message(MessageRefusal::RecipientLeft {
				run_id: target.run_id
			})
		);
		assert!(s.task(task)?.pending_notices(replacement)?.is_empty());
		assert_eq!(s.task(task)?.messages.len(), 3);
		Ok(())
	})
	.await;
}

#[tokio::test]
async fn sustained_interruptions_do_not_move_stall_deadlines() {
	let team = Team::start(2, &[]).await;
	let [peer, reader] = team.acquire(&team.runs).await.try_into().unwrap();
	let (task, run) = (team.task, reader.run_id);
	let start = team
		.change(|s, _| Ok(s.task(task)?.run(run)?.last_progress_at))
		.await;
	for minute in [1, 10, 15, 20, 24, 25] {
		team.change(|s, _| {
			let at = start + Span::minutes(minute);
			s.post_run(peer, urgent(format!("Edition {minute}"), run), at)?;
			let notice = s.next_urgent(reader, at)?.unwrap();
			assert!(s.note_urgent_interruption(reader, notice.id, at)?);
			s.begin_notice_turn(reader, None, at)?;
			assert!(
				s.turn(reader, at)?
					.unwrap()
					.notices
					.iter()
					.any(|n| n.id == notice.id)
			);
			s.note_inference_completed(reader, at)?;
			let r = s.task(task)?.run(run)?;
			assert_eq!(r.last_progress_at, start);
			assert_eq!(
				r.stall_warned_at,
				(minute > 15).then_some(start + Span::minutes(15))
			);
			let expected = match minute {
				15 => Stall::Warn,
				25 => Stall::Reclaim,
				_ => Stall::None,
			};
			assert_eq!(s.detect_stall(task, run, at)?, expected);
			Ok(())
		})
		.await;
	}
	team.change(|s, _| {
		assert_eq!(s.task(task)?.run(run)?.phase, RunPhase::Retired);
		Ok(())
	})
	.await;
}

#[tokio::test]
async fn all_1024_participants_can_ask_without_blocking_retirement() {
	let team = Team::start(1024, &[]).await;
	let id = team.task;
	let (reader, latest) = team
		.change(|s, now| {
			let mut questions = Vec::new();
			for (index, &run) in team.runs.iter().enumerate() {
				let auth = s.acquire(id, run, "reader", LEASE, now)?;
				let posted = s.post_run(
					auth,
					NewMessage {
						board_kind: Some(BoardEntryKind::Question),
						..message(format!("Page {index}?"), &[])
					},
					now,
				)?;
				questions.push(posted.id);
			}
			Ok((
				s.task(id)?.run(team.runs[0])?.authority(),
				questions.into_iter().rev().take(10).collect::<Vec<_>>(),
			))
		})
		.await;
	assert!(team.rows().await.is_empty());
	team.change(|s, now| {
		let t = s.task(id)?;
		assert_eq!(t.messages.len(), 1024);
		assert_eq!(t.runs.len(), 1024);
		assert!(t.inboxes.values().all(|i| i.unread.is_empty()));
		for run in t.runs.values() {
			assert!(!s.has_retirement_blocking_news(run.authority(), now)?);
		}
		let board = s.turn(reader, now)?.unwrap().board.unwrap();
		assert_eq!(board.by_kind[&BoardEntryKind::Question], 1023);
		assert_eq!(board.latest_question_ids, latest);
		assert!(s.turn(reader, now)?.is_none());
		let unseen = s.task(id)?.run(team.runs[1])?.authority();
		assert!(s.retire_naturally(unseen, now)?);
		assert!(s.retire_naturally(reader, now)?);
		Ok(())
	})
	.await;
	assert!(team.rows().await.is_empty());
}

struct Inference {
	context: String,
	reply: oneshot::Sender<ModelResponse>,
}

impl Inference {
	fn answer(self, text: &str, calls: &[(&str, Value)]) {
		self.reply
			.send(ModelResponse {
				text: text.into(),
				usage_complete: true,
				tool_calls: calls
					.iter()
					.map(|(name, arguments)| ToolCall {
						id: Uuid::new_v4().to_string(),
						name: (*name).into(),
						arguments: arguments.clone(),
					})
					.collect(),
				..Default::default()
			})
			.expect("the inference is still running");
	}
}

struct Model(mpsc::UnboundedSender<Inference>);

#[async_trait]
impl ModelProvider for Model {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		request: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> app::Result<ModelResponse> {
		let (reply, response) = oneshot::channel();
		self.0
			.send(Inference {
				context: json!(request.context).to_string(),
				reply,
			})
			.unwrap();
		Ok(response.await.expect("the test supplies a reply"))
	}
}

struct Driver {
	host: crate::worker::Runtime,
	model: Arc<Model>,
}

#[async_trait]
impl Runtime for Driver {
	fn free_slots(&self) -> u64 {
		self.host.free_slots()
	}

	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> app::Result<Binding> {
		let mut binding = self.host.bind(outside, run, attempt).await?;
		binding.provider = self.model.clone();
		Ok(binding)
	}

	async fn invoke(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> app::Result<ToolOutcome> {
		self.host.invoke(outside, invocation).await
	}

	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> app::Result<ToolOutcome> {
		self.host.reconcile(outside, invocation).await
	}

	async fn take_turn(&self, outside: &mut OutsideTx, turn: acp::Turn) -> app::Result<()> {
		self.host.take_turn(outside, turn).await
	}

	async fn cancel_turn(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		intent: acp::UrgentCancel,
	) -> app::Result<bool> {
		self.host.cancel_turn(outside, auth, intent).await
	}
}

struct Slot {
	execution: JoinHandle<app::Result<Option<RunPhase>>>,
	requests: mpsc::UnboundedReceiver<Inference>,
	news: watch::Sender<u64>,
	drain: watch::Sender<bool>,
}

impl Drop for Slot {
	fn drop(&mut self) {
		self.execution.abort();
	}
}

impl Slot {
	fn take(team: &Team, run_id: RunId) -> Self {
		let (send, requests) = mpsc::unbounded_channel();
		let (news, receive) = watch::channel(0);
		let (drain, draining) = watch::channel(false);
		let space = ScratchSpace {
			workspace_id: team.ws,
			task_id: team.task,
			run_id,
		};
		let store = Arc::new(team.store.clone());
		let driver = Driver {
			host: crate::worker::host(&store).unwrap(),
			model: Arc::new(Model(send)),
		};
		let settings = Settings {
			worker_id: Uuid::new_v4().to_string(),
			lease: Duration::from_secs(30),
			steps_per_slot: NonZeroU16::new(16).unwrap(),
		};
		let worker = Arc::new(
			Worker::new(
				store.clone(),
				Arc::new(driver),
				store,
				Arc::new(aidash_harness::NoopExecutionPods),
				settings,
				draining,
			)
			.unwrap(),
		);
		let execution = tokio::spawn(async move {
			let (_stop, signal) = watch::channel(None);
			test_root(async |outside| {
				worker
					.execute_with_news(outside, space, signal, receive)
					.await
			})
			.await
		});
		Self {
			execution,
			requests,
			news,
			drain,
		}
	}

	fn signal(&self) {
		self.news.send_modify(|seq| *seq += 1);
	}

	async fn next(&mut self) -> Inference {
		timeout(PATIENCE, async {
			tokio::select! {
				Some(request) = self.requests.recv() => request,
				result = &mut self.execution => panic!("Worker stopped before inference: {result:?}"),
			}
		})
		.await
		.expect("Worker enters inference")
	}

	async fn finish(mut self, expected: RunPhase) {
		let phase = timeout(PATIENCE, &mut self.execution)
			.await
			.expect("Worker releases the Slot")
			.unwrap()
			.unwrap();
		assert_eq!(phase, Some(expected));
	}
}

#[tokio::test]
async fn directed_reply_committed_before_final_answer_requires_another_turn() {
	let team = Team::start(2, &[]).await;
	let (reader, peer) = (team.runs[0], team.acquire(&team.runs[1..]).await[0]);
	let mut slot = Slot::take(&team, reader);
	slot.next()
		.await
		.answer("", &[("message_post", json!({"body":"Index checked"}))]);
	let finishing = slot.next().await;
	let reply_id = team
		.change(|s, now| {
			let first = &s.task(team.task)?.messages[0];
			assert_eq!(first.body, "Index checked");
			let reply = NewMessage {
				reply_to: Some(first.id),
				..message("Check appendix B too", &[])
			};
			let posted = s.post_run(peer, reply, now)?;
			Ok(posted.id)
		})
		.await;
	finishing.answer("Tentative result", &[]);
	let reconsidered = slot.next().await;
	assert!(reconsidered.context.contains("Check appendix B too"));
	assert!(reconsidered.context.contains(&reply_id.to_string()));
	team.change(|s, now| {
		s.post_run(
			peer,
			NewMessage {
				board_kind: Some(BoardEntryKind::Question),
				..message("Anyone need help?", &[])
			},
			now,
		)?;
		Ok(())
	})
	.await;
	reconsidered.answer("Checked both", &[]);
	slot.finish(RunPhase::Retired).await;
	team.change(|s, _| {
		let task = s.task(team.task)?;
		assert_eq!(task.messages.last().unwrap().body, "Checked both");
		assert_eq!(task.run(reader)?.phase, RunPhase::Retired);
		Ok(())
	})
	.await;
}

#[tokio::test]
async fn event_eleven_before_ten_survives_worker_handover() {
	let mut team = Team::start(2, &[]).await;
	let sender = team.acquire(&team.runs[..1]).await[0];
	let (task, run) = (team.task, team.runs[1]);
	let mut first = Slot::take(&team, run);
	let original = first.next().await;
	let (ten, eleven, b) = team
		.change(|s, now| {
			for n in 1..10 {
				s.post_run(
					sender,
					message(format!("{n} {}", "頁".repeat(395)), &[run]),
					now,
				)?;
			}
			let ten = s.post_run(sender, message("未読".repeat(400), &[run]), now)?;
			let eleven = s.post_run(sender, urgent("Index replaced", run), now)?;
			assert_eq!((ten.task_seq, eleven.task_seq), (10, 11));
			Ok((ten.id, eleven.id, s.task(task)?.run(run)?.authority()))
		})
		.await;
	first.signal();
	let early = first.next().await;
	assert!(original.reply.is_closed());
	assert!(early.context.contains("Index replaced"));
	assert!(!early.context.contains("未読"));
	first.drain.send_replace(true);
	early.answer("Provisional", &[]);
	first.finish(RunPhase::Ready).await;
	let mut fresh = Store::new(team.db.pool().await, team.store.blobs.clone());
	fresh.test_root = team.store.test_root.clone();
	fresh.identity = team.store.identity.clone();
	team.store = fresh;
	let rows = team.rows().await;
	assert!(
		rows.iter()
			.any(|r| r.task_seq == 10 && r.presented_at.is_none())
	);
	assert!(
		rows.iter()
			.any(|r| r.task_seq == 11 && r.presented_at.is_some() && r.interrupted_at.is_some())
	);
	team.change(|s, _| {
		let inbox = &s.task(task)?.inboxes[&run];
		assert_eq!(inbox.contiguous_task_seq, 9);
		assert!(matches!(
			inbox.exceptions[&11],
			NoticeException::EarlyPresented { .. }
		));
		assert_eq!(inbox.unread.len(), 1);
		assert_eq!(inbox.unread[0].kind.message_id(), Some(ten));
		assert_eq!(inbox.unread[0].presented_at, None);
		Ok(())
	})
	.await;
	let mut slot = Slot::take(&team, run);
	let resumed = slot.next().await;
	assert!(resumed.context.contains("未読"));
	assert_eq!(resumed.context.matches("Index replaced").count(), 1);
	team.change(|s, now| {
		let auth = s.task(task)?.run(run)?.authority();
		assert!(auth.generation > b.generation);
		assert!(s.next_urgent(auth, now)?.is_none());
		let interrupted = s.task(task)?.inboxes[&run]
			.presented
			.iter()
			.find(|n| n.kind.message_id() == Some(eleven))
			.unwrap()
			.id;
		assert!(!s.note_urgent_interruption(auth, interrupted, now)?);
		let inbox = &s.task(task)?.inboxes[&run];
		assert_eq!(inbox.contiguous_task_seq, 11);
		assert_eq!(inbox.interruptions.len(), 1);
		assert_eq!(
			inbox
				.presented
				.iter()
				.filter(|n| n.kind.message_id() == Some(eleven))
				.count(),
			1
		);
		Ok(())
	})
	.await;
	resumed.answer("Checked", &[]);
	slot.finish(RunPhase::Retired).await;
}

#[tokio::test]
async fn ninety_second_inference_survives_alternating_peers_but_not_an_approved_goal() {
	let team = Team::start(3, &[]).await;
	let (run, task) = (team.runs[0], team.task);
	let [a, b] = team.acquire(&team.runs[1..]).await.try_into().unwrap();
	let mut slot = Slot::take(&team, run);
	let first = slot.next().await;
	let reader = team
		.change(|s, now| {
			for recipients in [vec![], vec![run, b.run_id]] {
				let bad = NewMessage {
					recipient_run_ids: recipients,
					..urgent("Broadcast", run)
				};
				assert_eq!(
					refusal(s.post_run(a, bad, now).unwrap_err()),
					WorkRefusal::Message(MessageRefusal::UrgentRequiresSingleRecipient)
				);
			}
			let no_reason = NewMessage {
				reason: None,
				..urgent("Unexplained", run)
			};
			assert_eq!(
				refusal(s.post_run(a, no_reason, now).unwrap_err()),
				WorkRefusal::Message(MessageRefusal::UrgentRequiresReason)
			);
			s.post_run(a, urgent("Wrong source", run), now)?;
			s.post_run(a, urgent("Second request", b.run_id), now)?;
			let excess = &s.task(task)?.inboxes[&b.run_id].unread[0];
			assert_eq!(
				(excess.priority, excess.delivery_state),
				(High, NoticeDeliveryState::Downgraded)
			);
			Ok(s.task(task)?.run(run)?.authority())
		})
		.await;
	slot.signal();
	let protected = slot.next().await;
	assert!(first.reply.is_closed());
	assert!(protected.context.contains("Wrong source"));
	let goal = "Compare both appendices";
	let proposal = Invocation {
		id: Uuid::new_v4(),
		authority: b,
		investigating: None,
		started_in: Some(b.generation),
		call: ToolCall {
			id: "proposal".into(),
			name: "goal_propose".into(),
			arguments: json!({"proposed_text": goal, "reason": "The index moved"}),
		},
	};
	let host = crate::worker::host(&team.store).unwrap();
	test_root(async |outside| host.invoke(outside, proposal).await.unwrap()).await;
	team.change(|s, now| {
		let t = s.task(task)?;
		let proposed = t.messages.last().unwrap();
		assert!(proposed.body.contains(goal));
		assert_eq!(proposed.board_kind, Some(BoardEntryKind::Question));
		assert_eq!(t.task.current_goal_revision, GoalRevision::FIRST);
		assert!(t.inboxes[&run].peer_protected(now));
		assert!(s.next_urgent(reader, now)?.is_none());
		Ok(())
	})
	.await;
	slot.signal();
	assert!(!protected.reply.is_closed());
	let approved = api(
		&team.store,
		&team.headers,
		format!("/api/workspaces/{}/tasks/{task}/goal", team.ws),
		Some(json!({"text": goal, "expected_revision":1})),
	)
	.await;
	assert_eq!(approved["revision"], 2);
	assert_eq!(approved["agreed_by"], json!(team.owner));
	slot.signal();
	let uninterrupted = slot.next().await;
	assert!(protected.reply.is_closed());
	assert!(uninterrupted.context.contains(goal));
	let started = tokio::time::Instant::now();
	for (seconds, peer) in [(30, b), (60, a), (90, b)] {
		tokio::time::sleep_until(started + Duration::from_secs(seconds)).await;
		team.change(|s, now| {
			let sent = s.post_run(peer, urgent(format!("Correction {seconds}"), run), now)?;
			let inbox = &s.task(task)?.inboxes[&run];
			assert!(!inbox.inference_completed_since_interruption);
			assert!(inbox.peer_protected(now));
			let n = inbox
				.unread
				.iter()
				.find(|n| n.kind.message_id() == Some(sent.id))
				.unwrap();
			assert_eq!(
				(n.priority, n.delivery_state),
				(High, NoticeDeliveryState::Downgraded)
			);
			assert_eq!(inbox.interruptions.len(), 2);
			assert!(s.next_urgent(reader, now)?.is_none());
			Ok(())
		})
		.await;
		slot.signal();
		assert!(!uninterrupted.reply.is_closed());
	}
	assert!(started.elapsed() >= Duration::from_secs(90));
	uninterrupted.answer("Read the corrections", &[]);
	let follow_up = slot.next().await;
	for seconds in [30, 60, 90] {
		assert!(follow_up.context.contains(&format!("Correction {seconds}")));
	}
	team.change(|s, now| {
		let inbox = &s.task(task)?.inboxes[&run];
		assert!(inbox.inference_completed_since_interruption);
		assert!(!inbox.peer_protected(now));
		s.post_run(a, urgent("New edition", run), now)?;
		assert!(s.next_urgent(reader, now)?.is_some());
		Ok(())
	})
	.await;
	slot.signal();
	let after = slot.next().await;
	assert!(follow_up.reply.is_closed());
	assert!(after.context.contains("New edition"));
	after.answer("Done", &[]);
	slot.finish(RunPhase::Retired).await;
	team.change(|s, now| {
		let inbox = &s.task(task)?.inboxes[&run];
		assert!(inbox.inference_completed_since_interruption);
		let last = inbox.last_peer_interruption_at.unwrap();
		assert!(inbox.peer_protected(last + Span::seconds(29)));
		assert!(!inbox.peer_protected(last + Span::seconds(30)));
		assert_eq!(inbox.interruptions.len(), 3);
		assert!(last <= now);
		Ok(())
	})
	.await;
}

struct FakeRunner {
	jobs: mpsc::UnboundedReceiver<AcpStart>,
	cancels: mpsc::UnboundedReceiver<Uuid>,
	status: Arc<Mutex<BTreeMap<Uuid, &'static str>>>,
	_front: Fixture,
	_server: MockServiceWorker,
}

impl FakeRunner {
	async fn start(team: &mut Team) -> Self {
		let server = MockServiceWorker::new();
		let status = Arc::new(Mutex::new(BTreeMap::new()));
		let (submitted, jobs) = mpsc::unbounded_channel();
		let (cancel, cancels) = mpsc::unbounded_channel();
		let live_pods: Arc<Mutex<BTreeMap<String, u64>>> = Arc::default();
		let pods = live_pods.clone();
		server.handle(
			rest::post(regex::Regex::new("/pods/ensure$").unwrap()).respond_with(move |req| {
				let ask: Value = req.body_json().unwrap();
				let space = ask["placement"]["scratch_space_id"]
					.as_str()
					.unwrap_or("space")
					.to_owned();
				let pod_gen = ask["placement"]["pod_generation"].as_u64().unwrap_or(1);
				let mut map = pods.lock().unwrap();
				let reused = map.get(&space).copied() == Some(pod_gen);
				map.insert(space, pod_gen);
				MockResponse::json(json!({
					"protocol": "aidash-runner/3",
					"pod": "pod",
					"claim": "claim",
					"pod_uid": format!("uid-{pod_gen}"),
					"node": "node-1",
					"reused": reused,
				}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/pods/suspend$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({
					"outcome": "suspended",
					"terminated": 0,
					"reason": null,
				}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/pods/renew$").unwrap()).respond_with(|req| {
				let ask: Value = req.body_json().unwrap();
				MockResponse::json(json!({"lease_expires_at": ask["lease_expires_at"]}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/pods/stop$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({"gone": false, "stopped": true, "deleted": false}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/pods/delete$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({"gone": false, "stopped": false, "deleted": true}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/pods/retire$").unwrap())
				.respond_with(|_| MockResponse::json(json!({"stopped": [1]}))),
		);
		server.handle(
			rest::post(regex::Regex::new("/files/manifest$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({
					"files": [],
					"skipped_symlinks": [],
					"truncated": false,
				}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/files/usage$").unwrap())
				.respond_with(|_| MockResponse::json(json!({"bytes": 0, "root_bytes": 0}))),
		);
		for unsupported in [
			"/packages$",
			"/scratch/fingerprint$",
			"/scratch/archive$",
			"/scratch/restore$",
		] {
			server.handle(
				rest::post(regex::Regex::new(unsupported).unwrap()).respond_with(|_| {
					MockResponse::json(json!({
						"code": "route_not_found",
						"message": "not implemented in mock",
					}))
					.with_status(404)
				}),
			);
		}
		let submitted_jobs = status.clone();
		server.handle(
			rest::post(regex::Regex::new("/acp/start$").unwrap()).respond_with(move |request| {
				let envelope: TaskRequest<AcpStart> = request.body_json().unwrap();
				let start = envelope.request;
				let id = start.operation_id;
				if submitted_jobs
					.lock()
					.unwrap()
					.insert(id, "running")
					.is_none()
				{
					submitted.send(start).unwrap();
				}
				MockResponse::json(json!({"operation_id":id,"status":"running"}))
			}),
		);
		let known = status.clone();
		server.handle(
			rest::post(regex::Regex::new("/acp/status$").unwrap()).respond_with(move |request| {
				let ask: Value = request.body_json().unwrap();
				let id: Uuid = ask["operation_id"].as_str().unwrap().parse().unwrap();
				let state = known.lock().unwrap().get(&id).copied().unwrap_or("absent");
				MockResponse::json(json!({"operation_id":id,"status":state}))
			}),
		);
		server.handle(
			rest::post(regex::Regex::new("/acp/cancel$").unwrap()).respond_with(move |request| {
				let ask: Value = request.body_json().unwrap();
				let id: Uuid = ask["operation_id"].as_str().unwrap().parse().unwrap();
				let _ = cancel.send(id);
				MockResponse::json(json!({"operation_id":id,"status":"cancelled"}))
			}),
		);
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		team.store.runner = Some(Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		}));
		Self {
			jobs,
			cancels,
			status,
			_front: front,
			_server: server,
		}
	}

	async fn next(&mut self, team: &Team, harness: Harness) -> Pod {
		let start = timeout(PATIENCE, self.jobs.recv())
			.await
			.expect("Runner job")
			.unwrap();
		assert_eq!(start.harness, harness.to_string());
		let op = start.operation_id.into();
		let control = start.control;
		let mut pod = Pod {
			store: team.store.clone(),
			op,
			harness,
			token: control.token,
			status: self.status.clone(),
			manifest: Value::Null,
		};
		assert!(control.url.ends_with(&format!("{ROUTES}jobs/{op}")));
		let data = pod.control("GET", "manifest", "", StatusCode::OK).await;
		pod.manifest = serde_json::from_slice(&data).unwrap();
		assert_eq!(pod.manifest["harness"], json!(harness));
		pod
	}
}

struct Pod {
	store: Store,
	op: OperationId,
	harness: Harness,
	token: String,
	status: Arc<Mutex<BTreeMap<Uuid, &'static str>>>,
	manifest: Value,
}

async fn send(store: &Store, request: http::Request<Bytes>, expected: StatusCode) -> Bytes {
	let (head, body) = request.into_parts();
	let response = respond(store.clone(), &head, Full::new(body)).await;
	let status = response.status();
	let bytes = response.into_body().collect().await.unwrap().to_bytes();
	assert_eq!(status, expected, "{}: {bytes:?}", head.uri.path());
	bytes
}

impl Pod {
	async fn control(
		&self,
		method: &str,
		path: &str,
		body: impl Into<Bytes>,
		expected: StatusCode,
	) -> Bytes {
		let adapter = format!(
			"{}@{}",
			self.harness.as_str(),
			self.harness.verified_adapter()
		);
		let request = http::Request::builder()
			.method(method)
			.uri(format!("{ROUTES}jobs/{}/{path}", self.op))
			.header("authorization", format!("Bearer {}", self.token))
			.header(aidash_runner_protocol::job::ACP_ADAPTER_HEADER, adapter)
			.body(body.into())
			.unwrap();
		send(&self.store, request, expected).await
	}

	async fn tool(&self, name: &str, arguments: Value) -> Value {
		let body = json!({"call_id":Uuid::new_v4(),"name":name,"arguments":arguments});
		let reply = self
			.control("POST", "tools", body.to_string(), StatusCode::OK)
			.await;
		let value: Value = serde_json::from_slice(&reply).unwrap();
		assert_ne!(value["result"]["status"], "rejected", "{name}: {value}");
		value
	}

	async fn event(&self, sequence: u64, payload: Value) {
		let body = json!({"records":[{"sequence":sequence,"method":"session/update","source":"live","payload":payload}]});
		let reply = self
			.control("POST", "events", body.to_string(), StatusCode::OK)
			.await;
		assert!(serde_json::from_slice::<Value>(&reply).unwrap()["interrupt"].is_null());
	}

	async fn gateway(&self, body: Value) -> Value {
		let path = format!("{ROUTES}gateway/{}", self.op);
		let body = body.to_string();
		let proof = tokens::service_proof(&self.store, &path, body.as_bytes()).unwrap();
		let request = http::Request::post(&path)
			.header("x-aidash-gateway-proof", proof)
			.body(body.into())
			.unwrap();
		serde_json::from_slice(&send(&self.store, request, StatusCode::OK).await).unwrap()
	}

	async fn admit(&self) -> (RunAuthority, AttemptId) {
		let attempt: AttemptId = Uuid::new_v4().into();
		let answer = self
			.gateway(json!({"ask":"admit","api":"anthropic","attempt":attempt,
			"token":self.manifest["gateway"]["headers"][GATEWAY_HEADER]}))
			.await;
		assert_eq!(answer["answer"], "admitted");
		(
			serde_json::from_value(answer["authority"].clone()).unwrap(),
			attempt,
		)
	}

	async fn complete(&self, reason: &str) {
		let body = json!({"reply":{"status":"stopped","reason":reason,"session":"edition-session",
			"prompt_queued":true,"final_text":"Compared."},"write_back_failed":[]});
		self.control("POST", "complete", body.to_string(), StatusCode::NO_CONTENT)
			.await;
		self.status
			.lock()
			.unwrap()
			.insert(self.op.get(), "completed");
	}
}

impl Team {
	async fn exchange(&self, run: RunId) -> Value {
		test_root(async |outside| {
			self.store
				.read_task(outside, self.ws, self.task, |s, _| {
					Ok(s.task(self.task)?.kept::<Value>(run, "acp")?.unwrap())
				})
				.await
				.unwrap()
		})
		.await
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_write_defers_urgent_ids_until_explicit_read_on_a_spent_turn() {
	let mut team = Team::start(1, &[Harness::ClaudeCode]).await;
	let mut runner = FakeRunner::start(&mut team).await;
	let (run, task) = (team.runs[1], team.task);
	let slot = Slot::take(&team, run);
	let pod = runner.next(&team, Harness::ClaudeCode).await;
	let remaining = async || {
		team.change(|s, _| {
			Ok(s.task(task)?.inboxes[&run]
				.turn_budget
				.as_ref()
				.unwrap()
				.remaining_bytes)
		})
		.await
	};
	assert_eq!(remaining().await, 8192);
	for (kind, batches, entries) in [
		(BoardEntryKind::Question, 8, 8),
		(BoardEntryKind::Finding, 3, 3),
	] {
		for batch in 0..batches {
			team.change(|s, now| {
				for i in 0..entries {
					s.post_person(
						team.owner,
						task,
						NewMessage {
							board_kind: Some(kind),
							..message(format!("Page {batch}-{i}"), &[])
						},
						now,
					)?;
				}
				Ok(())
			})
			.await;
			let before = remaining().await;
			let answer = pod.tool("participant_list", json!({})).await;
			let board = &answer["notices"][0]["kind"];
			assert_eq!(board["kind"], "board");
			assert_eq!(board["by_kind"][kind.as_str()], entries);
			assert!(remaining().await < before);
		}
	}
	assert_eq!(remaining().await, 0);
	let deferred = team
		.change(|s, now| s.post_person(team.owner, task, message("One more page", &[run]), now))
		.await;
	let spent = pod.tool("participant_list", json!({})).await;
	assert_eq!(spent["notices"], json!([]));
	assert!(
		team.rows()
			.await
			.iter()
			.any(|n| n.message_id == Some(deferred.id.get()) && n.presented_at.is_none())
	);
	let (auth, attempt) = pod.admit().await;
	pod.event(1, json!({"sessionUpdate":"tool_call","toolCallId":"write","kind":"edit","title":"Save index","status":"in_progress"})).await;
	let text = "本の訂正".repeat(150);
	let goal = "索引を修正".repeat(120);
	let (posted, revised) = team
		.change(|s, now| {
			let posted = s.post_person(team.owner, task, urgent(&text, run), now)?;
			s.revise_goal(
				task,
				team.owner,
				GoalRevision::FIRST,
				GoalText::parse(goal.clone())?,
				now,
			)?;
			Ok((posted.id, s.task(task)?.messages.last().unwrap().id))
		})
		.await;
	for _ in 0..2 {
		let intent = test_root(async |outside| {
			acp::poll_urgent_cancellation(outside, &team.store, auth, pod.op, false)
				.await
				.unwrap()
		})
		.await;
		assert!(intent.is_none());
	}
	let exchange = team.exchange(run).await;
	let open = &exchange["open"];
	assert_eq!(open["active_gateway_attempts"], json!([attempt]));
	assert_eq!(open["deferred_urgent_count"], 2);
	assert!(open["deferred_since"].is_string() && open["urgent_cancel"].is_null());
	assert_eq!(remaining().await, 0);
	assert!(runner.cancels.try_recv().is_err());
	let settled = pod
		.gateway(
			json!({"ask":"settle","authority":auth,"attempt":attempt,"outcome":{"state":"unknown"}}),
		)
		.await;
	assert_eq!(settled["answer"], "done");
	pod.event(
		2,
		json!({"sessionUpdate":"tool_call_update","toolCallId":"write","status":"completed"}),
	)
	.await;
	let answer = pod.tool("participant_list", json!({})).await;
	let indicator = &answer["notices"][0]["kind"];
	assert_eq!(indicator["kind"], "urgent_indicator");
	assert_eq!(indicator["urgent_message_ids"], json!([revised, posted]));
	assert_eq!(indicator["current_goal_revision"], 2);
	let unread = pod
		.tool(
			"message_read",
			json!({"unread_notices":true,"after_task_seq":deferred.task_seq,"limit":2}),
		)
		.await;
	assert_eq!(unread["notices"], answer["notices"]);
	let page = unread["result"]["data"].as_array().unwrap();
	assert_eq!(page.len(), 2);
	assert_eq!(
		indicator["urgent_notice_ids"],
		json!([page[1]["id"], page[0]["id"]])
	);
	assert!(page.iter().all(|n| n["presented_at"].is_null()));
	let pending = team.change(|s, _| s.task(task)?.pending_notices(run)).await;
	assert_eq!(
		pending
			.iter()
			.filter(|n| n.priority == Urgent && n.presented_at.is_none())
			.count(),
		2
	);
	let open = &team.exchange(run).await["open"];
	assert_eq!(open["deferred_urgent_count"], 2);
	assert!(open["deferral_latency_ms"].as_i64().unwrap() > 0);
	let read = pod
		.tool("message_read", json!({"message_ids":[posted]}))
		.await;
	assert_eq!(read["result"]["data"][0]["body"], text);
	assert_eq!(
		read["notices"][0]["kind"]["urgent_message_ids"],
		json!([revised])
	);
	let revision = pod
		.tool("message_read", json!({"message_ids":[revised]}))
		.await;
	assert_eq!(revision["result"]["data"][0]["goal_revision"], 2);
	assert!(
		revision["result"]["data"][0]["body"]
			.as_str()
			.unwrap()
			.contains(&goal)
	);
	assert_eq!(revision["notices"], json!([]));
	assert_eq!(remaining().await, 0);
	team.change(|s, _| {
		let t = s.task(task)?;
		assert!(t.pending_notices(run)?.iter().all(|n| n.priority != Urgent));
		assert!(t.inboxes[&run].interruptions.is_empty());
		assert!(
			t.inboxes[&run]
				.presented
				.iter()
				.any(|n| n.kind.message_id() == Some(posted) && n.presented_at.is_some())
		);
		Ok(())
	})
	.await;
	assert_eq!(pod.tool("retire", json!({})).await["interrupt"], "stop");
	pod.complete("end_turn").await;
	slot.finish(RunPhase::Retired).await;
}

fn from(peer: RunAuthority) -> Condition {
	Condition::MessageFrom {
		run_id: peer.run_id,
	}
}

fn wait(any_of: Vec<Condition>, seconds: u32) -> PeerWait {
	PeerWait {
		any_of,
		timeout_seconds: Some(seconds),
	}
}

fn suspend(
	s: &mut WorkspaceState,
	auth: RunAuthority,
	request: PeerWait,
	now: DateTime<Utc>,
) -> app::Result<()> {
	let outcome = s.peer_wait(auth, request, now)?;
	assert!(
		matches!(outcome, PeerWaitOutcome::Waiting(_)),
		"{outcome:?}"
	);
	assert!(
		s.task(auth.task_id)?
			.run(auth.run_id)?
			.lease_holder_worker_id
			.is_none()
	);
	Ok(())
}

#[tokio::test]
async fn circular_waits_refuse_only_the_last_edge_and_unwind_on_messages() {
	for count in [2, 3] {
		let team = Team::start(count, &[]).await;
		let runs = team.acquire(&team.runs).await;
		for pair in runs.windows(2) {
			team.change(|s, now| suspend(s, pair[0], wait(vec![from(pair[1])], 300), now))
				.await;
		}
		let mut writer = *runs.last().unwrap();
		team.change(|s, now| {
			let error = s
				.peer_wait(writer, wait(vec![from(runs[0])], 300), now)
				.unwrap_err();
			let why = refusal(error);
			assert_eq!(why, WorkRefusal::PeerWait(PeerWaitRefusal::CircularWait));
			assert!(why.to_string().contains("independent condition"), "{why}");
			s.admit(writer, now)?;
			Ok(())
		})
		.await;
		for &reader in runs[..runs.len() - 1].iter().rev() {
			let sent = team
				.change(|s, now| {
					let before = s
						.task(team.task)?
						.run(reader.run_id)?
						.peer_wait
						.as_ref()
						.unwrap();
					assert_eq!(before.any_of, [from(writer)]);
					s.post_run(writer, message("Check complete", &[reader.run_id]), now)
				})
				.await;
			writer = team
				.change(|s, now| {
					let t = s.task(team.task)?;
					assert_eq!(t.run(reader.run_id)?.phase, RunPhase::Ready);
					assert_eq!(t.wait_inputs[&reader.run_id]["message_id"], json!(sent.id));
					s.acquire(team.task, reader.run_id, "resumed", LEASE, now)
				})
				.await;
		}
	}
}

#[tokio::test]
async fn cycles_with_elapsed_claim_expiry_or_a_live_peer_can_resume() {
	for exit in ["elapsed", "claim", "peer"] {
		let team = Team::start(3, &[]).await;
		let [a, b, independent] = team.acquire(&team.runs).await.try_into().unwrap();
		let task = team.task;
		let (at, condition) = team
			.change(|s, now| {
				let (delay, condition) = match exit {
					"elapsed" => (Span::seconds(12), Condition::Elapsed { seconds: 12 }),
					"claim" => {
						let resource = ClaimedResource::new(task, "page", "3", "v1")?;
						let (claim_id, _) = s.claim_work(independent, resource, now)?;
						(
							Span::minutes(5),
							Condition::ClaimReleased {
								claim_id,
								claim_generation: Some(aidash_domain::ids::ClaimGeneration::FIRST),
							},
						)
					}
					_ => (Span::seconds(1), from(independent)),
				};
				suspend(s, a, wait(vec![from(b)], 900), now)?;
				suspend(s, b, wait(vec![from(a), condition.clone()], 900), now)?;
				Ok((now + delay, condition))
			})
			.await;
		team.change(|s, _| {
			let before = at - Span::milliseconds(1);
			s.task_mut(task)?.resolve_peer_waits(before)?;
			assert!(s.task(task)?.run(b.run_id)?.peer_wait.is_some());
			if exit == "peer" {
				s.post_run(independent, message("Page available", &[]), at)?;
			}
			let resumed = s.acquire(task, b.run_id, "next", LEASE, at)?;
			let result = &s.task(task)?.wait_inputs[&b.run_id];
			assert_eq!(result["kind"], "matched");
			assert_eq!(result["condition"], json!(condition));
			s.post_run(resumed, message("Confirmed", &[]), at)?;
			assert_eq!(s.task(task)?.run(a.run_id)?.phase, RunPhase::Ready);
			Ok(())
		})
		.await;
	}
}

#[tokio::test]
async fn peer_wait_releases_all_claims_in_arrival_order_and_suppresses_overdue() {
	let team = Team::start(4, &[]).await;
	let task = team.task;
	let [holder, first, second, working] = team.acquire(&team.runs).await.try_into().unwrap();
	let page = |n| ClaimedResource::new(task, "page", n, "v1").unwrap();
	let (since, claim) = team
		.change(|s, now| {
			let since = now - Span::minutes(8);
			let (id, _) = s.claim_work(holder, page("1"), since)?;
			s.claim_work(holder, page("2"), since)?;
			for peer in [first, second] {
				suspend(
					s,
					peer,
					wait(
						vec![Condition::ClaimReleased {
							claim_id: id,
							claim_generation: None,
						}],
						900,
					),
					since,
				)?;
			}
			Ok((since, id))
		})
		.await;
	team.change(|s, _| {
		let t = s.task(task)?;
		let queue = &t
			.claims
			.iter()
			.find(|c| c.id == claim)
			.unwrap()
			.waiting_run_ids;
		assert_eq!(queue, &[first.run_id, second.run_id]);
		assert!(t.claims.iter().all(|c| c.is_live(since)));
		suspend(s, holder, wait(vec![from(working)], 900), since)
	})
	.await;
	test_root(async |outside| {
		team.store
			.workspace_tx(outside, team.ws, async |tx| {
				let mut rows = crate::models::TaskRuns::rows(tx, team.ws.get()).await?;
				let row = rows
					.iter_mut()
					.find(|r| r.id == holder.run_id.get())
					.unwrap();
				assert!(row.lease_holder_worker_id.is_none() && row.lease_expires_at.is_none());
				assert_eq!(row.peer_wait_deadline_at, Some(since + Span::minutes(15)));
				row.phase_changed_at = since;
				row.put(tx).await
			})
			.await
			.unwrap()
	})
	.await;
	team.change(|s, now| {
		let t = s.task(task)?;
		let wait = t.run(holder.run_id)?.peer_wait.as_ref().unwrap();
		assert!(now >= wait.registered_at + Span::minutes(8) && now < wait.deadline_at);
		assert_eq!(t.claims.len(), 2);
		assert!(t.claims.iter().all(|c| c.released_at == Some(since)));
		for peer in [first, second] {
			let run = t.run(peer.run_id)?;
			assert_eq!(run.phase, RunPhase::Ready);
			assert!(run.lease_holder_worker_id.is_none());
		}
		assert_eq!(
			t.claims
				.iter()
				.find(|c| c.id == claim)
				.unwrap()
				.waiting_run_ids,
			[first.run_id, second.run_id]
		);
		let overdue = |at| {
			s.run_alerts(team.owner, at)
				.unwrap()
				.iter()
				.any(|a| a.run_id == holder.run_id && a.kind == RunAlertKind::WaitingOverdue)
		};
		assert!(!overdue(now));
		assert!(overdue(wait.deadline_at));
		Ok(())
	})
	.await;
	let monitoring = team.get("monitoring", "WorkspaceMonitoring").await;
	assert_eq!(monitoring["notice_delivery"]["peer_waiting_runs"], 1);
	assert!(
		!monitoring["alerts"]
			.as_array()
			.unwrap()
			.iter()
			.any(|a| a["kind"] == "waiting_overdue" && a["run_id"] == json!(holder.run_id))
	);
	team.change(|s, now| {
		s.post_run(working, message("Your turn", &[holder.run_id]), now)?;
		let old = s.acquire(task, holder.run_id, "prior holder", LEASE, now)?;
		assert_eq!(s.claim_work(old, page("1"), now)?.1, Acquisition::Waiting);
		let later = s.acquire(task, second.run_id, "second", LEASE, now)?;
		assert_eq!(s.claim_work(later, page("1"), now)?.1, Acquisition::Waiting);
		s.stop_run(task, first.run_id, team.owner, now)?;
		let (_, grant) = s.claim_work(later, page("1"), now)?;
		assert!(matches!(grant, Acquisition::Granted(g) if g.get() == 2));
		Ok(())
	})
	.await;
}

#[tokio::test]
async fn fourth_timeout_request_is_refused_without_erasing_stall_or_review_state() {
	let team = Team::start(3, &[]).await;
	let [mut reader, source, working] = team.acquire(&team.runs).await.try_into().unwrap();
	let (task, run) = (team.task, reader.run_id);
	let (mut now, rounds) = team
		.change(|s, _| {
			let now = s.task(task)?.run(run)?.last_progress_at + Span::minutes(15);
			assert_eq!(s.detect_stall(task, run, now)?, Stall::Warn);
			Ok((now, s.task(task)?.task.all_retired_review_rounds))
		})
		.await;
	let mut conditions = vec![from(source), Condition::Mention];
	for (index, seconds) in [900, 7, 3].into_iter().enumerate() {
		conditions.reverse();
		team.change(|s, _| suspend(s, reader, wait(conditions.clone(), seconds), now))
			.await;
		team.change(|s, _| {
			let at = now + Span::seconds(1);
			s.post_run(
				working,
				NewMessage {
					board_kind: Some(BoardEntryKind::Progress),
					..message(format!("Checked chapter {index}"), &[])
				},
				at,
			)?;
			assert!(s.task(task)?.run(run)?.peer_wait.is_some());
			Ok(())
		})
		.await;
		now += Span::seconds(seconds.into());
		reader = team
			.change(|s, _| {
				let resumed = s.acquire(task, run, "resumed", LEASE, now)?;
				let t = s.task(task)?;
				assert_eq!(t.wait_inputs[&run]["kind"], "timed_out");
				let r = t.run(run)?;
				assert_eq!(
					usize::from(r.peer_wait_history.consecutive_timeouts),
					index + 1
				);
				assert_eq!(r.stall_warned_at, Some(now));
				assert_eq!(r.last_progress_at, now - Span::minutes(15));
				assert_eq!(r.stall(now + Span::minutes(10)), Stall::Reclaim);
				Ok(resumed)
			})
			.await;
	}
	team.change(|s, _| {
		let rejected = s.peer_wait(reader, wait(conditions, 100), now).unwrap_err();
		assert_eq!(
			refusal(rejected),
			WorkRefusal::PeerWait(PeerWaitRefusal::RepeatedTimeoutWithoutProgress)
		);
		assert_eq!(s.admit(reader, now)?.phase, RunPhase::Running);
		assert_eq!(s.task(task)?.task.all_retired_review_rounds, rounds);
		Ok(())
	})
	.await;
}

impl Pod {
	async fn post(&self, recipient: RunId, body: &str, priority: &str) -> Value {
		let mut args = json!({"recipient_run_ids":[recipient],"body":body,"priority":priority});
		if priority == "urgent" {
			args["reason"] = json!("The input has changed");
		}
		let answer = self.tool("message_post", args).await;
		let posted = &answer["result"]["data"];
		assert_eq!(posted["body"], body, "{answer}");
		assert_eq!(posted["recipient_run_ids"], json!([recipient]));
		posted["id"].clone()
	}

	fn prompt(&self) -> &str {
		self.manifest["request"]["text"].as_str().unwrap()
	}
}

fn notice<'a>(detail: &'a Value, id: &Value, recipient: RunId) -> &'a Value {
	let notices = detail["notices"].as_array().unwrap();
	let mut matches = notices.iter().filter(|n| n["message_id"] == *id);
	let n = matches.next().expect("Message has a visible Notice");
	assert!(matches.next().is_none());
	assert_eq!(n["run_id"], json!(recipient));
	n
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_engines_exchange_messages_cancel_safe_inference_and_replay_history() {
	let mut team = Team::start(
		1,
		&[Harness::ClaudeCode, Harness::Codex, Harness::Antigravity],
	)
	.await;
	let [internal, claude, codex, gravity] = team.runs[..] else {
		panic!("four Participants")
	};
	let mut runner = FakeRunner::start(&mut team).await;
	let task = format!("tasks/{}", team.task);
	let mut reader = Slot::take(&team, internal);
	reader
		.next()
		.await
		.answer("", &[("participant_list", json!({}))]);
	let participants = reader.next().await;
	for id in &team.runs {
		assert!(participants.context.contains(&id.to_string()));
	}
	let condition = json!({"kind":"message_from", "run_id":gravity});
	participants.answer(
		"",
		&[
			(
				"message_post",
				json!({"body":"Compare the index","recipient_run_ids":[codex],"priority":"normal"}),
			),
			(
				"peer_wait",
				json!({"any_of":[condition],"timeout_seconds":900}),
			),
		],
	);
	reader.finish(RunPhase::WaitingForOperation).await;
	let waiting = team.get(&task, "TaskDetail").await;
	let runs = waiting["runs"].as_array().unwrap();
	for (id, engine) in [
		(internal, "internal_model"),
		(claude, "claude_code"),
		(codex, "codex"),
		(gravity, "antigravity"),
	] {
		let run = runs.iter().find(|r| r["id"] == json!(id)).unwrap();
		assert_eq!(run["engine_kind"], engine);
	}
	let registration = &runs.iter().find(|r| r["id"] == json!(internal)).unwrap()["peer_wait"];
	conforms("PeerWaitRegistration", registration);
	assert_eq!(registration["any_of"], json!([condition]));
	let normal = waiting["notices"][0]["message_id"].clone();
	assert!(normal.is_string());
	let pending = notice(&waiting, &normal, codex);
	assert_eq!(pending["delivery_state"], "pending");
	assert!(pending["presented_at"].is_null());
	let metrics = team.get("monitoring", "WorkspaceMonitoring").await;
	assert_eq!(metrics["notice_delivery"]["peer_waiting_runs"], 1);

	let claude_slot = Slot::take(&team, claude);
	let author = runner.next(&team, Harness::ClaudeCode).await;
	let roster = author.tool("participant_list", json!({})).await;
	let peers = roster["result"]["data"].as_array().unwrap();
	assert_eq!(peers.len(), 4);
	assert!(
		peers.iter().any(
			|p| p["run_id"] == json!(internal) && p["execution_state"]["wait_reason"] == "peer"
		)
	);
	let extra = author.post(codex, "Use the signed copy", "high").await;
	let (auth, attempt) = author.admit().await;
	assert_eq!(auth.run_id, claude);
	let active = team.exchange(claude).await;
	assert_eq!(active["open"]["active_gateway_attempts"], json!([attempt]));
	assert_eq!(active["open"]["calls"], json!([]));

	let codex_slot = Slot::take(&team, codex);
	let editor = runner.next(&team, Harness::Codex).await;
	assert!(editor.prompt().contains("Compare the index"));
	assert!(editor.prompt().contains("Use the signed copy"));
	let high = editor.post(gravity, "Check the signature", "high").await;
	let gravity_slot = Slot::take(&team, gravity);
	let verifier = runner.next(&team, Harness::Antigravity).await;
	assert!(verifier.prompt().contains("Check the signature"));
	let wake = verifier
		.post(internal, "Signature verified", "normal")
		.await;
	let mut resumed = Slot::take(&team, internal);
	let report = resumed.next().await;
	assert!(report.context.contains("Signature verified"));
	assert!(report.context.contains(wake.as_str().unwrap()));

	let urgent = editor.post(claude, "Stop using the draft", "urgent").await;
	claude_slot.signal();
	let operation = timeout(PATIENCE, runner.cancels.recv())
		.await
		.unwrap()
		.unwrap();
	assert_eq!(operation, author.op.get());
	let intent = team.exchange(claude).await;
	let cancel = &intent["open"]["urgent_cancel"];
	assert_eq!(cancel["operation"], json!(author.op));
	assert_eq!(cancel["generation"], json!(auth.generation));
	let limited = editor.post(claude, "Appendix superseded", "urgent").await;
	let during = team.get(&task, "TaskDetail").await;
	let interrupted = notice(&during, &urgent, claude);
	assert_eq!(interrupted["id"], cancel["notice_id"]);
	assert!(interrupted["interrupted_at"].is_string());
	assert!(interrupted["presented_at"].is_null());
	assert_eq!(
		notice(&during, &limited, claude)["delivery_state"],
		"downgraded"
	);

	author
		.control(
			"PUT",
			"archives/session",
			"saved session",
			StatusCode::NO_CONTENT,
		)
		.await;
	author.complete("cancelled").await;
	let again = runner.next(&team, Harness::ClaudeCode).await;
	assert_ne!(again.op, author.op);
	assert_eq!(again.manifest["request"]["session"], "edition-session");
	assert_eq!(
		again
			.control("GET", "archives/session", "", StatusCode::OK)
			.await,
		Bytes::from_static(b"saved session")
	);
	assert!(again.prompt().contains("Stop using the draft"));
	assert!(again.prompt().contains("Appendix superseded"));
	let exchange = team.exchange(claude).await;
	assert_eq!(exchange["broken"], 0);
	assert_eq!(exchange["open"]["generation"], json!(auth.generation));
	team.change(|s, now| {
		s.admit(auth, now)?;
		let t = s.task(team.task)?;
		assert!(!t.retry_waits.contains_key(&claude));
		assert_eq!(t.inboxes[&claude].interruptions.len(), 1);
		Ok(())
	})
	.await;
	assert!(runner.cancels.try_recv().is_err());
	report.answer("Confirmed", &[]);
	resumed.finish(RunPhase::Retired).await;
	for pod in [&again, &editor, &verifier] {
		assert_eq!(pod.tool("retire", json!({})).await["interrupt"], "stop");
		pod.complete("end_turn").await;
	}
	for slot in [claude_slot, codex_slot, gravity_slot] {
		slot.finish(RunPhase::Retired).await;
	}

	let detail = team.get(&task, "TaskDetail").await;
	let timeline = team.get(&format!("{task}/timeline"), "TaskTimeline").await;
	assert_eq!(timeline["notices"], detail["notices"]);
	assert_eq!(timeline["task"]["notices"], detail["notices"]);
	conforms("TaskNoticeItem[]", &detail["notices"]);
	for (id, sender, receiver, priority) in [
		(&normal, internal, codex, "normal"),
		(&extra, claude, codex, "high"),
		(&high, codex, gravity, "high"),
		(&wake, gravity, internal, "normal"),
		(&urgent, codex, claude, "urgent"),
		(&limited, codex, claude, "urgent"),
	] {
		let row = notice(&detail, id, receiver);
		assert_eq!(
			row["priority"],
			if id == &urgent { "urgent" } else { "high" }
		);
		assert_eq!(
			row["delivery_state"],
			if id == &limited {
				"downgraded"
			} else {
				"presented"
			}
		);
		assert!(row["presented_at"].is_string());
		assert_eq!(row["interrupted_at"].is_string(), id == &urgent);
		let sent = timeline["messages"]
			.as_array()
			.unwrap()
			.iter()
			.find(|m| m["id"] == *id)
			.unwrap();
		assert_eq!(sent["author_id"], json!(sender));
		assert_eq!(sent["priority"], priority);
		assert_eq!(sent["recipient_run_ids"], json!([receiver]));
	}
	let activities = timeline["activities"].as_array().unwrap();
	let resolved = activities
		.iter()
		.find(|a| {
			a["run_id"] == json!(internal)
				&& a["activity_kind"] == "coordination_call"
				&& a["label"] == "peer_wait"
				&& a["payload"]["resolved_at"].is_string()
		})
		.expect("resolved wait history");
	assert_eq!(resolved["payload"]["peer_wait"], *registration);
	assert_eq!(resolved["payload"]["resolution"]["message_id"], wake);
	let monitoring = team.get("monitoring", "WorkspaceMonitoring").await;
	let delivery = &monitoring["notice_delivery"];
	assert_eq!(delivery["peer_waiting_runs"], 0);
	assert_eq!(delivery["interruptions"], 1);
	assert_eq!(delivery["downgraded"], 1);
	assert_eq!(delivery["deferred"], 0);
	let mut latencies: Vec<_> = activities
		.iter()
		.filter(|a| {
			a["activity_kind"] == "notice_delivered" && a["payload"]["presented_at"].is_string()
		})
		.map(|a| a["payload"]["latency_ms"].as_u64().unwrap())
		.collect();
	latencies.sort_unstable();
	assert_eq!(latencies.len(), 6);
	assert_eq!(delivery["p50_ms"], latencies[2]);
	assert_eq!(delivery["p95_ms"], latencies[5]);
}
