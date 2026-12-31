//! ADR 0294, required checks 2 through 7. Each scenario owns a migrated PostgreSQL clone.
use super::*;
use crate::{
	database::test_root,
	http,
	models::{
		InferenceAttempts, Messages, RunActivities, RunNotices, TaskRuns, TaskStateEvents, Tasks,
	},
	scaling, tasks_db,
	testing::{hire, workspace},
};
use aidash_application::{
	coordination::{InferenceRoute, WorkspaceState},
	external_operations::{Action, DispatchDecision},
	ports::{CoreNatsSignal, SignalPublisher},
	provider_access::KeylessAccess,
	registry::AgentDraft,
};
use aidash_domain::{
	AgentEngine, BoardEntryKind, NoticePriority, PeerWait, PeerWaitCondition, PeerWaitOutcome,
	RunId,
	artifact::NewArtifact,
	budgets::{NewReservation, Payment, Purpose, ReservationState},
	consent::CallEffect,
	duties::{Definition, Schedule, Trigger},
	external_operations::{
		DispatchPermit, OperationState, Payload, Receipt, ReceiptCheck, ReceiptOutcome,
		ReceiptSource, Settlement, VerifiedReceipt,
	},
	identity::Principal,
	ids::{AttemptId, ConnectionId, GoalRevision, MessageId, OperationId},
	keyless::PermittedOrigins,
	message::NewMessage,
	provider::usage::{ProviderCost, ReportedUsage},
	run_activity::{NewActivity, RunActivityKind},
	task::{AgentRef, GoalText, NewTask, TaskLimits},
};
use aidash_integrations::nats::{SignalRole, SignalScope};
use aidash_test_infra::nats::CertifiedNats;
use bytes::Bytes;
use chrono::{DateTime, Duration as Span, Utc};
use http_body_util::{BodyExt, Full};
use hyper::{Request, body::Incoming, client::conn::http2::SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use prost::Message as Proto;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::{
	net::{TcpListener, TcpStream},
	sync::oneshot,
	task::JoinSet,
	time::{Instant, timeout},
};

const LIMIT: Duration = Duration::from_secs(10);

fn create(s: &mut WorkspaceState, agents: &[AgentRef], now: DateTime<Utc>) -> Result<TaskId> {
	let count = agents.len() as u16;
	s.start_task(
		NewTask {
			id: Uuid::now_v7().into(),
			workspace_id: s.workspace.id,
			requester: s.tenant.owner_identity_id,
			title: "Review".into(),
			goal: GoalText::parse("Review the report.")?,
			limits: TaskLimits {
				initial_participants: count,
				max_concurrency: count,
				..Default::default()
			},
			duty_event_id: None,
		},
		agents,
		now,
	)
}

async fn start(store: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> RunAuthority {
	let agent = hire(store, outside, ws, "reader", "Read the report.").await;
	store
		.transact(outside, ws, |s, now| {
			let task = create(s, &[agent], now)?;
			let run = *s.task(task)?.runs.keys().next().unwrap();
			s.acquire(task, run, "first", Span::minutes(2), now)
		})
		.await
		.unwrap()
}

fn wait(
	s: &mut WorkspaceState,
	auth: RunAuthority,
	seconds: u32,
	now: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
	let request = PeerWait {
		any_of: vec![PeerWaitCondition::Elapsed { seconds: 120 }],
		timeout_seconds: Some(seconds),
	};
	let PeerWaitOutcome::Waiting(w) = s.peer_wait(auth, request, now)? else {
		panic!("wait resolved at registration")
	};
	Ok(w.deadline_at)
}

// Decode the KEDA schema independently of the server's private protobuf types.
#[derive(Clone, Proto)]
struct ActiveResponse {
	#[prost(bool, tag = "1")]
	result: bool,
}

#[derive(Clone, Proto)]
struct MetricsResponse {
	#[prost(message, repeated, tag = "1")]
	values: Vec<MetricValue>,
}

#[derive(Clone, PartialEq, Proto)]
struct MetricValue {
	#[prost(string, tag = "1")]
	name: String,
	#[prost(int64, tag = "2")]
	value: i64,
	#[prost(double, tag = "3")]
	value_float: f64,
}

struct Scaler {
	client: SendRequest<Full<Bytes>>,
	stop: watch::Sender<bool>,
	tasks: JoinSet<()>,
}

impl Scaler {
	async fn start(store: &Store, events: Option<mpsc::Receiver<WakeEvent>>) -> Self {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, rx) = watch::channel(false);
		let mut tasks = JoinSet::new();
		let serve = scaling::serve(store.clone(), Some(listener), events, rx);
		tasks.spawn(async move { serve.await.unwrap() });
		let socket = TcpStream::connect(address).await.unwrap();
		let (client, connection) =
			hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
				.await
				.unwrap();
		tasks.spawn(async move {
			let _ = connection.await;
		});
		Self {
			client,
			stop,
			tasks,
		}
	}

	async fn rpc(&mut self, method: &str) -> Incoming {
		// Empty ScaledObjectRef, or GetMetricsRequest with that ref and the advertised metric.
		let payload: &[u8] = if method == "GetMetrics" {
			b"\x0a\x00\x12\x0cdemand_slots"
		} else {
			&[]
		};
		let mut body = vec![0];
		body.extend((payload.len() as u32).to_be_bytes());
		body.extend(payload);
		let request = Request::post(format!(
			"http://localhost/externalscaler.ExternalScaler/{method}"
		))
		.header("content-type", "application/grpc")
		.header("te", "trailers")
		.body(Full::new(Bytes::from(body)))
		.unwrap();
		let reply = timeout(LIMIT, self.client.send_request(request))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(reply.status(), 200);
		assert_eq!(reply.headers()["content-type"], "application/grpc");
		reply.into_body()
	}

	async fn poll(&mut self, slots: i64) {
		let mut active = self.rpc("IsActive").await;
		assert_eq!(read::<ActiveResponse>(&mut active).await.result, slots > 0);
		status(active, "0").await;
		let mut metrics = self.rpc("GetMetrics").await;
		assert_eq!(
			read::<MetricsResponse>(&mut metrics).await.values,
			[MetricValue {
				name: "demand_slots".into(),
				value: slots,
				value_float: slots as f64,
			}]
		);
		status(metrics, "0").await;
	}

	async fn shutdown(self) {
		self.stop.send_replace(true);
		drop(self.client);
		timeout(LIMIT, self.tasks.join_all()).await.unwrap();
	}
}

async fn read<T: Proto + Default>(stream: &mut Incoming) -> T {
	let data = timeout(LIMIT, stream.frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	assert_eq!(data[0], 0);
	assert_eq!(
		u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize,
		data.len() - 5
	);
	T::decode(&data[5..]).unwrap()
}

async fn status(mut stream: Incoming, expected: &str) {
	let trailer = timeout(LIMIT, stream.frame())
		.await
		.unwrap()
		.unwrap()
		.unwrap()
		.into_trailers()
		.expect("unexpected sample before gRPC status");
	assert_eq!(trailer["grpc-status"], expected);
}

#[derive(Debug, Clone, Copy)]
enum Deadline {
	Duty,
	Peer,
	Lease,
	EarlierDuty,
}

#[tokio::test]
async fn zero_workers_receive_each_deadline_including_a_lost_move() {
	for kind in [
		Deadline::Duty,
		Deadline::Peer,
		Deadline::EarlierDuty,
		Deadline::Lease,
	] {
		let (_fixture, db, ws, owner) = workspace().await;
		let due = test_root(async |outside| match kind {
			Deadline::Duty | Deadline::EarlierDuty => db
				.transact(outside, ws, |s, now| {
					let definition = Definition {
						title: "Report".into(),
						goal: GoalText::parse("Read the report.")?,
						trigger: Trigger::Schedule(Schedule::Interval { every_seconds: 60 }),
						input: Default::default(),
						connection_id: None,
						poll_script_tool_id: None,
						filter_script_tool_id: None,
						coalesce_by_key: false,
						initial_participants: 1,
					};
					let id = s.draft_duty(Principal::Person(owner), definition.clone(), now)?;
					s.enable_duty(owner, id, &definition, now)?;
					let due = now
						+ Span::seconds(if matches!(kind, Deadline::EarlierDuty) {
							60
						} else {
							2
						});
					s.duties.duties.get_mut(&id).unwrap().next_due_at = Some(due);
					Ok(due)
				})
				.await
				.unwrap(),
			Deadline::Peer | Deadline::Lease => {
				let auth = start(&db, outside, ws).await;
				db.transact_task(outside, ws, auth.task_id, |s, now| {
					if matches!(kind, Deadline::Peer) {
						return wait(s, auth, 2, now);
					}
					let due = now + Span::seconds(2);
					s.task_mut(auth.task_id)?
						.runs
						.get_mut(&auth.run_id)
						.unwrap()
						.lease_expires_at = Some(due);
					Ok(due)
				})
				.await
				.unwrap()
			}
		})
		.await;
		let mut scaler = Scaler::start(&db, None).await;
		let mut stream = scaler.rpc("StreamIsActive").await;
		// A valid lease already counts toward capacity. Recovery must push again at expiry.
		assert_eq!(
			read::<ActiveResponse>(&mut stream).await.result,
			matches!(kind, Deadline::Lease)
		);
		let due = test_root(async |outside| {
			assert_eq!(db.earliest_deadline(outside).await.unwrap(), Some(due));
			if matches!(kind, Deadline::EarlierDuty) {
				db.transact(outside, ws, |s, now| {
					let earlier = now + Span::milliseconds(700);
					assert!(earlier < due);
					s.duties.duties.values_mut().next().unwrap().next_due_at = Some(earlier);
					Ok(earlier)
				})
				.await
				.unwrap()
			} else {
				due
			}
		})
		.await;
		let budget = (due - Utc::now()).to_std().unwrap() + Duration::from_secs(1);
		let pushed = timeout(budget, read::<ActiveResponse>(&mut stream))
			.await
			.unwrap_or_else(|_| panic!("no {kind:?} activation within 1 s of eligibility"));
		let delay = Utc::now() - due;
		eprintln!(
			"{kind:?} eligibility_to_push_ms={}",
			delay.num_milliseconds()
		);
		assert!(
			pushed.result && (Span::zero()..=Span::seconds(1)).contains(&delay),
			"{kind:?}: {delay:?}"
		);
		let sample = test_root(async |outside| db.worker_demand(outside).await.unwrap()).await;
		assert_eq!(sample.demand_slots, 1);
		assert_eq!(
			match kind {
				Deadline::Duty | Deadline::EarlierDuty => sample.due_duties,
				Deadline::Peer => sample.released_waits,
				Deadline::Lease => sample.expired_leases,
			},
			1
		);
		drop(stream);
		scaler.shutdown().await;
	}
}

async fn bus(
	broker: &CertifiedNats,
	drivers: &mut JoinSet<()>,
	role: SignalRole,
	free: usize,
) -> (SignalBus, mpsc::Receiver<WakeEvent>) {
	let identity = match role {
		SignalRole::Server => "server",
		SignalRole::Worker => "worker",
		SignalRole::Egress => "egress-gateway",
	};
	let scope = SignalScope::new("aidash://integration", "faults", "default").unwrap();
	let (bus, mut rx, driver) = SignalBus::new(&broker.url(identity), scope, role).unwrap();
	bus.set_free_slots(free);
	drivers.spawn(driver.run());
	assert_eq!(
		timeout(LIMIT, rx.recv()).await.unwrap(),
		Some(WakeEvent::RecheckPostgres)
	);
	(bus, rx)
}

// Hold real Worker calls at an upstream socket. The test decides when to drop each connection.
async fn provider(db: &Store, ws: WorkspaceId) -> (TcpListener, AgentRef, KeylessAccess) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
	let access = KeylessAccess::permitting(PermittedOrigins::parse([&endpoint]).unwrap());
	let agent = test_root(async |outside| {
		crate::testing::in_tenant(db, outside, ws, |s, now| {
			let owner = s.tenant.owner_identity_id;
			let spec = serde_json::from_value(json!({
				"provider":"openai_compatible","model_id":"sample","endpoint":endpoint,
				"context_window":65536,"provider_max_output_tokens":1024,
				"modalities":["text"],"cost":{},"streaming":false
			}))?;
			let model = s.register_model(owner, "inference".into(), spec, None, now)?;
			s.save_agent(
				owner,
				AgentDraft {
					name: "Reader".into(),
					description: "Reads reports".into(),
					instructions: "Read the report.".into(),
					engine: AgentEngine::InternalModel { model_id: model.id },
					skill_ids: vec![],
					plugin_ids: vec![],
					removed_default_tools: Default::default(),
				},
				now,
			)
		})
		.await
	})
	.await;
	(listener, agent, access)
}

fn pod(
	db: &Store,
	keyless: KeylessAccess,
	free: usize,
	bus: SignalBus,
	events: mpsc::Receiver<WakeEvent>,
	tasks: &mut JoinSet<()>,
) -> (
	Arc<Runtime>,
	Arc<Routes>,
	mpsc::Receiver<Option<WorkReadySignal>>,
	watch::Sender<bool>,
) {
	let (stop, drain) = watch::channel(false);
	let runtime = Arc::new(Runtime {
		slots: Arc::new(Semaphore::new(free)),
		capacity: NonZeroU16::new(5).unwrap(),
		keyless,
		drain: drain.clone(),
		..host(db).unwrap()
	});
	let routes = Arc::new(Routes {
		bus: Some(bus),
		..Default::default()
	});
	let (tx, rx) = mpsc::channel(8);
	let listener = listen(runtime.clone(), routes.clone(), events, tx, drain);
	tasks.spawn(async move {
		listener.await.unwrap();
	});
	(runtime, routes, rx, stop)
}

async fn run_pod(
	runtime: Arc<Runtime>,
	routes: Arc<Routes>,
	inbox: mpsc::Receiver<Option<WorkReadySignal>>,
) {
	let worker = executor(&runtime.store, runtime.clone(), runtime.drain.clone()).unwrap();
	test_root(async move |outside| {
		coordinate(
			outside,
			worker,
			runtime,
			routes,
			Arc::new(tokio::sync::Mutex::new(inbox)),
		)
		.await
		.unwrap();
	})
	.await;
}

// The broker's own subscription list distinguishes leaving the queue from ignoring hints.
async fn queue_members(broker: &CertifiedNats) -> usize {
	use reinhardt::test::testcontainers::core::ExecCommand;
	let mut result = broker
		.container
		.exec(ExecCommand::new([
			"wget",
			"-qO-",
			"http://127.0.0.1:8222/subsz?subs=1",
		]))
		.await
		.unwrap();
	let report: Value = serde_json::from_slice(&result.stdout_to_vec().await.unwrap()).unwrap();
	report["subscriptions_list"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|subscription| subscription["qgroup"] == "workers")
		.count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_commit_relays_the_last_slot_to_five_free_slots() {
	let (_fixture, mut db, ws, _) = workspace().await;
	let (upstream, agent, keys) = provider(&db, ws).await;
	let mut config = CertifiedNats::default_config();
	config["http"] = json!("127.0.0.1:8222");
	let broker = CertifiedNats::start(config, false).await;
	let mut tasks = JoinSet::new();
	let (publisher, _changes) = bus(&broker, &mut tasks, SignalRole::Server, 0).await;
	db.signals = Some(Arc::new(tasks_db::signals::Publisher(publisher)));
	let (a, ra) = bus(&broker, &mut tasks, SignalRole::Worker, 1).await;
	let (b, rb) = bus(&broker, &mut tasks, SignalRole::Worker, 5).await;
	let (c, rc) = bus(&broker, &mut tasks, SignalRole::Worker, 0).await;
	assert_eq!(queue_members(&broker).await, 2);
	let (full, routes_c, inbox_c, _stop_c) = pod(&db, keys.clone(), 0, c, rc, &mut tasks);
	tasks.spawn(run_pod(full.clone(), routes_c.clone(), inbox_c));
	let (mut first, mut routes_a, mut inbox_a, _stop_a) =
		pod(&db, keys.clone(), 5, a, ra, &mut tasks);
	let (mut second, mut routes_b, mut inbox_b, _stop_b) = pod(&db, keys, 5, b, rb, &mut tasks);
	let mut occupied = first.slots.clone().try_acquire_many_owned(4).unwrap();
	assert_eq!(
		(first.free_slots(), second.free_slots(), full.free_slots()),
		(1, 5, 0)
	);
	let id = test_root(async |outside| {
		db.transact(outside, ws, |s, now| create(s, &vec![agent; 6], now))
			.await
			.unwrap()
	})
	.await;
	// Core NATS may choose either idle subscriber. If it chose B, move the four
	// occupied Slots before discovery so the first recipient always has one left.
	let hint = timeout(LIMIT, async {
		tokio::select! {
			hint = inbox_a.recv() => hint,
			hint = inbox_b.recv() => {
				std::mem::swap(&mut first,&mut second);
				std::mem::swap(&mut routes_a,&mut routes_b);
				std::mem::swap(&mut inbox_a,&mut inbox_b);
				occupied = first.slots.clone().try_acquire_many_owned(4).unwrap();
				hint
			}
		}
	})
	.await
	.unwrap()
	.unwrap()
	.unwrap();
	assert_eq!(hint.task_id, id.get());
	assert_eq!((first.free_slots(), second.free_slots()), (1, 5));
	assert_eq!(occupied.num_permits(), 4);
	// Gate each coordinator on its real queue delivery, excluding startup and timer scans.
	let run = |runtime, routes, hint| {
		let (tx, rx) = mpsc::channel(1);
		tx.try_send(Some(hint)).unwrap();
		run_pod(runtime, routes, rx)
	};
	let started = Instant::now();
	tasks.spawn(run(first.clone(), routes_a.clone(), hint));
	let relayed = timeout(Duration::from_secs(1), inbox_b.recv())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(relayed, hint);
	eprintln!("relay_ms={}", started.elapsed().as_millis());
	assert_eq!(queue_members(&broker).await, 1);
	tasks.spawn(run(second.clone(), routes_b.clone(), relayed));
	let mut calls = vec![];
	timeout(Duration::from_secs(30), async {
		for _ in 0..6 {
			calls.push(upstream.accept().await.unwrap().0);
		}
	})
	.await
	.unwrap();
	assert_eq!(
		(first.free_slots(), second.free_slots(), full.free_slots()),
		(0, 0, 0)
	);
	let held = |r: &Routes| {
		r.runs
			.lock()
			.unwrap()
			.keys()
			.copied()
			.collect::<BTreeSet<_>>()
	};
	let (one, five) = (held(&routes_a), held(&routes_b));
	assert_eq!((one.len(), five.len(), held(&routes_c).len()), (1, 5, 0));
	assert_eq!(queue_members(&broker).await, 0);
	assert!(one.is_disjoint(&five));
	while let Ok(event) = inbox_a.try_recv() {
		assert!(event.is_none());
	}
	test_root(async |outside| {
		db.read_task(outside, ws, id, |s, _| {
			let runs = &s.task(id)?.runs;
			assert_eq!(runs.len(), 6);
			assert!(runs.values().all(|r| r.phase == RunPhase::Running));
			assert_eq!(
				runs.keys().map(|r| r.get()).collect::<BTreeSet<_>>(),
				&one | &five
			);
			Ok(())
		})
		.await
		.unwrap()
	})
	.await;
	tasks.shutdown().await;
}

fn question(run: RunId, body: &str, priority: NoticePriority) -> NewMessage {
	NewMessage {
		id: Uuid::now_v7().into(),
		recipient_run_ids: vec![run],
		priority,
		reason: Some("review needed".into()),
		task_seq: 0,
		reply_to: None,
		board_kind: Some(BoardEntryKind::Question),
		body: body.into(),
		artifact_refs: vec![],
	}
}

fn activity(
	s: &mut WorkspaceState,
	task: TaskId,
	run: RunId,
	now: DateTime<Utc>,
	label: &str,
) -> Result<()> {
	s.record_activity(
		task,
		run,
		NewActivity {
			kind: RunActivityKind::CoordinationCall,
			label: label.into(),
			status: None,
			started_at: now,
			finished_at: Some(now),
			usage: Default::default(),
			payload: Default::default(),
		},
	)
}

async fn sse(
	client: &reqwest::Client,
	url: &str,
	cursor: Option<i64>,
) -> Vec<(i64, String, Value)> {
	let mut req = client.get(url).header("accept", "text/event-stream");
	if let Some(id) = cursor {
		req = req.header("last-event-id", format!("s.{id}"));
	}
	let mut response = req.send().await.unwrap().error_for_status().unwrap();
	assert!(
		response.headers()["content-type"]
			.to_str()
			.unwrap()
			.starts_with("text/event-stream")
	);
	let mut buf = vec![];
	loop {
		buf.extend(response.chunk().await.unwrap().unwrap());
		let Ok(text) = std::str::from_utf8(&buf) else {
			continue;
		};
		let records: Vec<_> = text
			.split_terminator("\n\n")
			.filter_map(|record| {
				let mut lines = record.lines();
				let seq = lines
					.next()?
					.strip_prefix("id: s.")?
					.parse::<i64>()
					.unwrap();
				let kind = lines
					.next()
					.unwrap()
					.strip_prefix("event: ")
					.unwrap()
					.to_owned();
				let data = lines.next()?.strip_prefix("data: ")?;
				Some((seq, kind, serde_json::from_str(data).ok()?))
			})
			.collect();
		if records.len() >= 3 && text.ends_with("\n\n") {
			assert!(records.windows(2).all(|w| w[0].0 < w[1].0));
			return records;
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_event_streams_resume_an_older_commit_after_disconnect() {
	let (_fixture, mut db, _, _) = workspace().await;
	let people = crate::identity::People::start().await;
	let (owner, headers, ws, task, early, late) = test_root(async |outside| {
		let (owner, headers) = people.sign_in(&mut db, outside, "reader").await;
		let reply = http::dispatch(
			&db,
			outside,
			&http::Request {
				method: "POST".into(),
				path: "/api/tenants".into(),
				headers: headers.clone(),
				query: Default::default(),
				body: json!({"label":"Reports"}).to_string().into(),
			},
		)
		.await
		.unwrap();
		let doc: Value = serde_json::from_slice(&reply.body).unwrap();
		let ws: WorkspaceId =
			serde_json::from_value(doc["default_workspace"]["id"].clone()).unwrap();
		let agent = hire(&db, outside, ws, "reader", "Read.").await;
		let (task, a, b) = db
			.transact(outside, ws, |s, now| {
				let task = create(s, &[agent.clone(), agent], now)?;
				let mut ids = s.task(task)?.runs.keys().copied();
				Ok((task, ids.next().unwrap(), ids.next().unwrap()))
			})
			.await
			.unwrap();
		(owner, headers, ws, task, a, b)
	})
	.await;
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let root = format!(
		"http://{}/api/workspaces/{ws}",
		listener.local_addr().unwrap()
	);
	let paths = [
		format!("{root}/events"),
		format!("{root}/tasks/{task}/events"),
	];
	let client = reqwest::Client::builder()
		.default_headers(headers)
		.no_proxy()
		.timeout(LIMIT)
		.build()
		.unwrap();
	let (stop, rx) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(http::serve(db.clone(), listener, rx, false));
	let (staged, ready) = oneshot::channel();
	let (release, commit) = oneshot::channel();
	let writer = db.clone();
	let second = database::provider_io::isolated_task(async move {
		test_root(async |outside| {
			writer
				.workspace_tx(outside, ws, async move |tx| {
					let at = crate::store::clock(tx).await?;
					let msg = question(late, "late message", NoticePriority::High);
					staged.send((msg.id, at)).unwrap();
					commit.await.unwrap();
					// Assign task_seq against the now committed A, retaining B's earlier event time.
					let (mut before, _) = crate::store::load(tx, ws).await?;
					before.tasks.clear();
					let metadata = tasks_db::load(tx, &mut before, Some(task)).await?;
					let mut after = before.clone();
					after.post_person(owner, task, msg, at)?;
					activity(&mut after, task, late, at, "late activity")?;
					after.stop_task(task, owner, crate::store::clock(tx).await?)?;
					tasks_db::save(tx, &before, &after, metadata, at).await?;
					tasks_db::stream::publish(tx, &before, &after, at).await
				})
				.await
				.unwrap()
		})
		.await
	});
	let first = async {
		let (older, at) = ready.await.unwrap();
		test_root(async |outside| {
			db.transact_task(outside, ws, task, |s, now| {
				let msg = s.post_person(
					owner,
					task,
					question(early, "first message", NoticePriority::High),
					now,
				)?;
				assert!(msg.id > older && msg.created_at > at);
				activity(s, task, early, now, "first activity")
			})
			.await
			.unwrap();
		})
		.await;
		let mut cursors = vec![];
		for path in &paths {
			let events = sse(&client, path, None).await;
			assert_eq!(
				events.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
				["state", "message", "activity"]
			);
			assert_eq!(events[1].2["body"], "first message");
			assert_eq!(events[2].2["label"], "first activity");
			cursors.push(events.last().unwrap().0);
		}
		release.send(()).unwrap();
		cursors
	};
	let (cursors, ()) = timeout(
		Duration::from_secs(30),
		futures_util::future::join(first, second),
	)
	.await
	.unwrap();
	for (path, cursor) in paths.iter().zip(cursors) {
		let events = sse(&client, path, Some(cursor)).await;
		assert_eq!(
			events.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
			["message", "activity", "state"]
		);
		assert!(events[0].0 > cursor);
		assert_eq!(events[0].2["body"], "late message");
		assert_eq!(events[1].2["label"], "late activity");
		assert_eq!(events[2].2["status"], "stopped");
	}
	stop.send_replace(true);
	tasks.join_next().await.unwrap().unwrap().unwrap();
}

fn reserve(s: &mut WorkspaceState, auth: RunAuthority, now: DateTime<Utc>) -> Result<AttemptId> {
	let id = Uuid::new_v4().into();
	s.reserve_inference(
		NewReservation {
			attempt_id: id,
			tenant_id: s.tenant.id,
			authority: auth,
			purpose: Purpose::Participant,
			request_digest: "e".repeat(64),
			payment: Payment::Included,
		},
		InferenceRoute {
			model: "Local".into(),
			connection_id: None,
		},
		now,
	)?;
	assert_eq!(s.reservations[&id].state, ReservationState::Dispatched);
	Ok(id)
}

fn usage() -> ReportedUsage {
	ReportedUsage {
		input_tokens: Some(42),
		output_tokens: Some(3),
		cost: Some(ProviderCost {
			nanocredits: 321,
			upstream_nanocredits: None,
		}),
		..Default::default()
	}
}

fn check_bill(s: &WorkspaceState, auth: RunAuthority, attempt: AttemptId) {
	let original = &s.reservations[&attempt];
	assert_eq!(original.run_id, auth.run_id);
	assert_eq!(original.execution_generation, auth.generation);
	assert_eq!(original.state, ReservationState::Completed);
	assert_eq!(original.actual_nanocredits, Some(321));
	assert_eq!(s.inference_usage[&attempt].input_tokens, Some(42));
	assert_eq!(s.task_spending(auth.task_id).spent_nanocredits, 321);
}

fn approve(
	s: &mut WorkspaceState,
	auth: RunAuthority,
	connection_id: ConnectionId,
	target: &str,
	now: DateTime<Utc>,
) -> Result<OperationId> {
	let op = s.reserve_external(
		auth,
		Action {
			connection_id,
			request: None,
			operation: "send".into(),
			target: target.into(),
			payload: Payload {
				destination: "mail.example".into(),
				arguments: json!({"text":target}),
			},
			effect: CallEffect::Changes,
			claim: None,
			attempt_id: None,
		},
		now,
	)?;
	let consent = s
		.task(auth.task_id)?
		.consents
		.iter()
		.find(|c| c.operation_id == op.id)
		.unwrap();
	s.decide_consent(
		s.tenant.owner_identity_id,
		auth.task_id,
		consent.id,
		&op.call(),
		true,
		now,
	)?;
	assert_eq!(
		s.task(auth.task_id)?
			.operations
			.iter()
			.find(|o| o.id == op.id)
			.unwrap()
			.state,
		OperationState::Reserved
	);
	Ok(op.id)
}

fn authorize(
	s: &mut WorkspaceState,
	auth: RunAuthority,
	op: OperationId,
	now: DateTime<Utc>,
) -> Result<Box<DispatchPermit>> {
	let DispatchDecision::Send(permit) = s.dispatch_external(auth, op, CallEffect::Changes, now)?
	else {
		panic!("expected dispatch permit")
	};
	Ok(permit)
}

async fn confirm(
	db: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	op: OperationId,
	permit: &DispatchPermit,
) {
	for expected in [
		Settlement::First(ReceiptOutcome::Succeeded),
		Settlement::Repeated,
	] {
		db.transact_task(outside, auth.workspace_id, auth.task_id, |s, now| {
			assert!(
				s.dispatch_external(auth, op, CallEffect::Changes, now)
					.is_err()
			);
			let evidence = VerifiedReceipt::new(
				permit.dispatch(),
				Receipt {
					source: ReceiptSource::ServiceRecord,
					reference: "mail-1".into(),
					outcome: ReceiptOutcome::Succeeded,
					supplied_by: None,
					recorded_at: now,
				},
				ReceiptCheck::ReadAtService,
			)?;
			assert_eq!(
				s.settle_external(auth.task_id, op, evidence, now)?,
				expected
			);
			Ok(())
		})
		.await
		.unwrap();
	}
	db.read_task(outside, auth.workspace_id, auth.task_id, |s, _| {
		let operation = s
			.task(auth.task_id)?
			.operations
			.iter()
			.find(|o| o.id == op)
			.unwrap();
		assert_eq!(operation.state, OperationState::Succeeded);
		assert_eq!(operation.last_dispatch(), Some(permit.dispatch()));
		assert_eq!(operation.receipts.len(), 2);
		assert_eq!(operation.receipts[0].reference, "mail-1");
		Ok(())
	})
	.await
	.unwrap();
}

async fn acquire(
	db: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	task: TaskId,
) -> RunAuthority {
	let (_stop, rx) = watch::channel(false);
	single(db, rx)
		.unwrap()
		.acquire_task_next(outside, ws, task)
		.await
		.unwrap()
		.unwrap()
		.0
}

async fn expire(db: &Store, outside: &mut OutsideTx, auth: RunAuthority) {
	db.transact_task(outside, auth.workspace_id, auth.task_id, |s, now| {
		s.admit(auth, now)?;
		s.task_mut(auth.task_id)?
			.runs
			.get_mut(&auth.run_id)
			.unwrap()
			.lease_expires_at = Some(now);
		Ok(())
	})
	.await
	.unwrap()
}

async fn present_once(
	db: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	expected: &[MessageId],
) {
	let (task, run) = (auth.task_id, auth.run_id);
	db.transact_task(outside, auth.workspace_id, task, |s, now| {
		s.begin_notice_turn(auth, None, now)?;
		let shown = s.turn(auth, now)?.expect("unread Notices lost");
		let ids: Vec<_> = shown
			.notices
			.iter()
			.map(|n| n.kind.message_id().unwrap())
			.collect();
		assert_eq!(ids, expected);
		s.task_mut(task)?
			.contexts
			.entry(run)
			.or_insert_with(|| json!({}))["received"] = json!(shown);
		Ok(())
	})
	.await
	.unwrap();
	db.transact_task(outside, auth.workspace_id, task, |s, now| {
		let t = s.task(task)?;
		assert!(t.pending_notices(run)?.is_empty());
		assert_eq!(
			t.contexts[&run]["received"]["notices"]
				.as_array()
				.unwrap()
				.len(),
			expected.len()
		);
		assert!(s.turn(auth, now)?.is_none_or(|n| n.notices.is_empty()));
		Ok(())
	})
	.await
	.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_during_inference_preserves_attempt_and_uncertain_dispatch() {
	use tokio::io::AsyncReadExt;
	let (_fixture, db, ws, owner) = workspace().await;
	let (upstream, agent, keys) = provider(&db, ws).await;
	let (_stop, drain) = watch::channel(false);
	let runtime = Arc::new(Runtime {
		slots: Arc::new(Semaphore::new(1)),
		keyless: keys,
		drain: drain.clone(),
		..host(&db).unwrap()
	});
	let worker = executor(&db, runtime, drain).unwrap();
	let (auth, started, op, permit) = test_root(async |outside| {
		let conn = Uuid::new_v4().into();
		crate::testing::connect(&db, outside, ws, conn, "mail.example", "send").await;
		let task = db
			.transact(outside, ws, |s, now| create(s, &[agent], now))
			.await
			.unwrap();
		let (auth, started) = worker
			.acquire_task_next(outside, ws, task)
			.await
			.unwrap()
			.unwrap();
		let op = db
			.transact_task(outside, ws, task, |s, now| {
				approve(s, auth, conn, "review", now)
			})
			.await
			.unwrap();
		let permit = db
			.transact_task(outside, ws, task, |s, now| authorize(s, auth, op, now))
			.await
			.unwrap();
		(auth, started, op, permit)
	})
	.await;
	let (task, run) = (auth.task_id, auth.run_id);
	let mut jobs = JoinSet::new();
	jobs.spawn(async move {
		let (_stop, rx) = watch::channel(None);
		let (_news, updates) = watch::channel(0);
		test_root(async |outside| {
			worker
				.execute_acquired(outside, auth, started, rx, updates)
				.await
				.unwrap()
		})
		.await
	});
	let (mut socket, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
	let mut buf = [0; 256];
	let read = timeout(LIMIT, socket.read(&mut buf))
		.await
		.unwrap()
		.unwrap();
	assert!(buf[..read].starts_with(b"POST /chat/completions"));
	let (attempt, msg) = test_root(async |outside| {
		db.transact_task(outside, ws, task, |s, now| {
			assert_eq!(s.reservations.len(), 1);
			let row = s.reservations.values().next().unwrap();
			assert_eq!(row.state, ReservationState::Dispatched);
			let id = row.attempt_id;
			let msg = s.post_person(
				owner,
				task,
				question(run, "still waiting", NoticePriority::High),
				now,
			)?;
			Ok((id, msg.id))
		})
		.await
		.unwrap()
	})
	.await;
	jobs.abort_all();
	assert!(jobs.join_next().await.unwrap().unwrap_err().is_cancelled());
	test_root(async |outside| {
		expire(&db, outside, auth).await;
		let next = acquire(&db, outside, ws, task).await;
		assert_eq!(next.run_id, run);
		assert!(next.generation > auth.generation);
		db.transact_task(outside, ws, task, |s, now| {
			s.reconcile_stale_dispatches(now)?;
			assert!(s.admit(auth, now).is_err());
			assert_eq!(
				s.task(task)?.operations[0].state,
				OperationState::DispatchedOutcomeUnknown
			);
			assert!(s.take_dispatch(next, op, None, now).is_err());
			Ok(())
		})
		.await
		.unwrap();
		present_once(&db, outside, next, &[msg]).await;
		for expected in [true, false] {
			assert_eq!(
				db.transact_task(outside, ws, task, |s, now| s.record_usage(
					attempt,
					usage(),
					now
				))
				.await
				.unwrap(),
				expected
			);
		}
		confirm(&db, outside, next, op, &permit).await;
		db.read_task(outside, ws, task, |s, _| {
			check_bill(s, auth, attempt);
			assert_eq!(s.reservations.len(), 1);
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
}

#[tokio::test]
async fn kill_after_run_news_keeps_the_interrupted_notice_unread() {
	let (_fixture, mut db, ws, owner) = workspace().await;
	let auth = test_root(async |outside| start(&db, outside, ws).await).await;
	let broker = CertifiedNats::start(CertifiedNats::default_config(), false).await;
	let mut drivers = JoinSet::new();
	let (publisher, _rx) = bus(&broker, &mut drivers, SignalRole::Server, 0).await;
	db.signals = Some(Arc::new(tasks_db::signals::Publisher(publisher)));
	let (worker, mut events) = bus(&broker, &mut drivers, SignalRole::Worker, 0).await;
	worker.set_active_runs([auth.run_id.get()]);
	assert_eq!(
		timeout(LIMIT, events.recv()).await.unwrap(),
		Some(WakeEvent::RecheckPostgres)
	);
	let (task, run) = (auth.task_id, auth.run_id);
	let urgent = test_root(async |outside| {
		db.transact_task(outside, ws, task, |s, now| {
			Ok(s.post_person(
				owner,
				task,
				question(run, "stop and review", NoticePriority::Urgent),
				now,
			)?
			.id)
		})
		.await
		.unwrap()
	})
	.await;
	let (interrupted, ready) = oneshot::channel();
	let victim = db.clone();
	let mut jobs = JoinSet::new();
	jobs.spawn(async move {
		let Some(WakeEvent::RunNews(hint)) = events.recv().await else {
			panic!("no run news")
		};
		assert_eq!(hint.run_id, run.get());
		test_root(async |outside| {
			victim
				.transact_task(outside, ws, task, |s, now| {
					let notice = s.next_urgent(auth, now)?.unwrap();
					assert_eq!(notice.id.get(), hint.notice_id);
					assert!(s.note_urgent_interruption(auth, notice.id, now)?);
					Ok(())
				})
				.await
				.unwrap()
		})
		.await;
		interrupted.send(()).unwrap();
		std::future::pending::<()>().await
	});
	timeout(LIMIT, ready).await.unwrap().unwrap();
	jobs.abort_all();
	assert!(jobs.join_next().await.unwrap().unwrap_err().is_cancelled());
	test_root(async |outside| {
		expire(&db, outside, auth).await;
		let next = acquire(&db, outside, ws, task).await;
		assert_eq!(next.run_id, run);
		assert!(next.generation > auth.generation);
		db.read_task(outside, ws, task, |s, now| {
			let inbox = &s.task(task)?.inboxes[&run];
			assert_eq!(inbox.interruptions.len(), 1);
			assert!(inbox.unread[0].presented_at.is_none());
			assert!(s.next_urgent(next, now)?.is_none());
			Ok(())
		})
		.await
		.unwrap();
		present_once(&db, outside, next, &[urgent]).await;
	})
	.await;
	drivers.shutdown().await;
}

#[tokio::test]
async fn kill_at_peer_wait_commit_recovers_both_sides_of_registration() {
	for committed in [false, true] {
		let (_fixture, db, ws, owner) = workspace().await;
		let auth = test_root(async |outside| start(&db, outside, ws).await).await;
		let (task, run) = (auth.task_id, auth.run_id);
		let victim = db.clone();
		let (entered, ready) = oneshot::channel();
		let mut jobs = JoinSet::new();
		jobs.spawn(async move {
			test_root(async |outside| {
				if committed {
					victim
						.transact_task(outside, ws, task, |s, now| wait(s, auth, 90, now))
						.await
						.unwrap();
					entered.send(()).unwrap();
					std::future::pending::<()>().await;
				} else {
					victim
						.workspace_tx(outside, ws, async move |tx| {
							let (mut before, _) = crate::store::load(tx, ws).await?;
							before.tasks.clear();
							let metadata = tasks_db::load(tx, &mut before, Some(task)).await?;
							let mut after = before.clone();
							let now = crate::store::clock(tx).await?;
							wait(&mut after, auth, 90, now)?;
							tasks_db::save(tx, &before, &after, metadata, now).await?;
							entered.send(()).unwrap();
							std::future::pending::<crate::Result<()>>().await
						})
						.await
						.unwrap();
				}
			})
			.await
		});
		timeout(LIMIT, ready).await.unwrap().unwrap();
		jobs.abort_all();
		assert!(jobs.join_next().await.unwrap().unwrap_err().is_cancelled());
		test_root(async |outside| {
			db.read_task(outside, ws, task, |s, _| {
				let r = s.task(task)?.run(run)?;
				assert_eq!(r.peer_wait.is_some(), committed);
				assert_eq!(
					r.phase,
					if committed {
						RunPhase::WaitingForOperation
					} else {
						RunPhase::Running
					}
				);
				Ok(())
			})
			.await
			.unwrap();
			if !committed {
				expire(&db, outside, auth).await;
			}
			let msg = db
				.transact_task(outside, ws, task, |s, now| {
					Ok(s.post_person(
						owner,
						task,
						question(run, "resume", NoticePriority::Urgent),
						now,
					)?
					.id)
				})
				.await
				.unwrap();
			let next = acquire(&db, outside, ws, task).await;
			assert_eq!(next.run_id, run);
			assert!(next.generation > auth.generation);
			present_once(&db, outside, next, &[msg]).await;
			db.read_task(outside, ws, task, |s, _| {
				assert!(s.task(task)?.run(run)?.peer_wait.is_none());
				Ok(())
			})
			.await
			.unwrap();
		})
		.await;
	}
}

#[rstest::rstest]
#[case::in_flight_only(false)]
#[case::reserved_and_in_flight(true)]
#[tokio::test]
async fn goal_revision_invalidates_only_unsent_operations(#[case] with_reservation: bool) {
	let (_fixture, db, ws, owner) = workspace().await;
	test_root(async |outside| {
		let conn = Uuid::new_v4().into();
		crate::testing::connect(&db, outside, ws, conn, "mail.example", "send").await;
		let auth = start(&db, outside, ws).await;
		let task = auth.task_id;
		let (pending, sent) = db
			.transact_task(outside, ws, task, |s, now| {
				let pending = with_reservation
					.then(|| approve(s, auth, conn, "first", now))
					.transpose()?;
				Ok((pending, approve(s, auth, conn, "second", now)?))
			})
			.await
			.unwrap();
		let permit = db
			.transact_task(outside, ws, task, |s, now| authorize(s, auth, sent, now))
			.await
			.unwrap();
		db.transact_task(outside, ws, task, |s, now| {
			s.revise_goal(
				task,
				owner,
				GoalRevision::FIRST,
				GoalText::parse("Hold all mail.")?,
				now,
			)?;
			Ok(())
		})
		.await
		.unwrap();
		db.transact_task(outside, ws, task, |s, now| {
			let t = s.task(task)?;
			assert_eq!(t.task.current_goal_revision.get(), 2);
			assert_eq!(
				t.messages.last().unwrap().board_kind,
				Some(BoardEntryKind::GoalRevised)
			);
			let operation = |id| t.operations.iter().find(|o| o.id == id).unwrap();
			assert_eq!(
				operation(sent).state,
				OperationState::DispatchedOutcomeUnknown
			);
			assert_eq!(operation(sent).last_dispatch(), Some(permit.dispatch()));
			s.participant(auth, now)?;
			if let Some(pending) = pending {
				let op = operation(pending);
				assert!(matches!(
					op.state,
					OperationState::DefinitelyNotSent | OperationState::Stopped
				));
				assert!(op.last_dispatch().is_none());
				assert!(op.consent.is_none());
				assert!(
					s.dispatch_external(auth, pending, CallEffect::Changes, now)
						.is_err()
				);
			}
			assert!(s.take_dispatch(auth, sent, None, now).is_err());
			Ok(())
		})
		.await
		.unwrap();
		confirm(&db, outside, auth, sent, &permit).await;
	})
	.await;
}

#[derive(Debug, Clone, Copy)]
enum Loss {
	Drop,
	FailedPublisher,
	Offline,
}

struct Fault {
	mode: Loss,
	observed: std::sync::Mutex<Vec<CoreNatsSignal>>,
	publisher: tasks_db::signals::Publisher,
}

#[async_trait]
impl SignalPublisher for Fault {
	async fn publish(&self, outside: &mut OutsideTx, signal: CoreNatsSignal) -> Result<()> {
		self.observed.lock().unwrap().push(signal);
		match self.mode {
			Loss::FailedPublisher => {
				Err(Error::Unavailable("publisher stopped after commit".into()))
			}
			Loss::Drop
				if matches!(
					signal,
					CoreNatsSignal::WorkReady { .. } | CoreNatsSignal::DemandChanged { .. }
				) =>
			{
				Ok(())
			}
			_ => self.publisher.publish(outside, signal).await,
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn missed_publications_activate_zero_and_wake_running_workers() {
	let broker = CertifiedNats::start(CertifiedNats::default_config(), true).await;
	for mode in [Loss::Drop, Loss::FailedPublisher, Loss::Offline] {
		let (_fixture, db, ws, _) = workspace().await;
		let (upstream, agent, keys) = provider(&db, ws).await;
		let mut tasks = JoinSet::new();
		let (server, events) = bus(&broker, &mut tasks, SignalRole::Server, 0).await;
		let (publisher, mut control) = bus(&broker, &mut tasks, SignalRole::Server, 0).await;
		let (worker, news) = bus(&broker, &mut tasks, SignalRole::Worker, 2).await;
		let mut scaler = Scaler::start(&db, Some(events)).await;
		let mut stream = scaler.rpc("StreamIsActive").await;
		assert!(!read::<ActiveResponse>(&mut stream).await.result);
		let fault = Arc::new(Fault {
			mode,
			observed: Default::default(),
			publisher: tasks_db::signals::Publisher(publisher),
		});
		let mut writer = db.clone();
		writer.signals = Some(fault.clone());
		if matches!(mode, Loss::Offline) {
			broker.container.stop().await.unwrap();
		} else {
			assert_eq!(
				broker.reported_server_user().await,
				"server.workload.aidash.internal"
			);
		}
		let commit = async || {
			let (id, at) = test_root(async |outside| {
				writer
					.transact(outside, ws, |s, now| {
						Ok((create(s, std::slice::from_ref(&agent), now)?, now))
					})
					.await
					.unwrap()
			})
			.await;
			let signals = std::mem::take(&mut *fault.observed.lock().unwrap());
			assert!(signals.contains(&CoreNatsSignal::DemandChanged { workspace_id: ws }));
			assert!(
				signals
					.iter()
					.any(|e| matches!(e,CoreNatsSignal::WorkReady{task_id,..} if *task_id==id))
			);
			(id, at)
		};
		let (first, at) = commit().await;
		assert!(
			timeout(Duration::from_secs(1), read::<ActiveResponse>(&mut stream))
				.await
				.unwrap()
				.result
		);
		let zero = Utc::now() - at;
		assert!(zero <= Span::seconds(1), "{mode:?}: {zero:?}");
		let (runtime, routes, inbox, _stop) = pod(&db, keys, 2, worker, news, &mut tasks);
		tasks.spawn(run_pod(runtime, routes, inbox));
		let _first_call = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
		let (second, at) = commit().await;
		let _second_call = timeout(Duration::from_secs(5), upstream.accept())
			.await
			.unwrap()
			.unwrap();
		let running = Utc::now() - at;
		eprintln!(
			"{mode:?} zero_ms={} running_ms={}",
			zero.num_milliseconds(),
			running.num_milliseconds()
		);
		assert!(running <= Span::seconds(5), "{mode:?}: {running:?}");
		test_root(async |outside| {
			db.read_workspace(outside, ws, |s, _| {
				for id in [first, second] {
					assert_eq!(
						s.task(id)?.runs.values().next().unwrap().phase,
						RunPhase::Running
					);
				}
				Ok(())
			})
			.await
			.unwrap()
		})
		.await;
		if matches!(mode, Loss::Offline) {
			broker.container.start().await.unwrap();
			assert_eq!(
				timeout(Duration::from_secs(20), control.recv())
					.await
					.unwrap(),
				Some(WakeEvent::RecheckPostgres)
			);
			let signal = aidash_integrations::nats::DemandChangedSignal {
				workspace_id: ws.get(),
			};
			timeout(LIMIT, async {
				loop {
					server.publish_demand_changed(signal);
					if let Ok(Some(WakeEvent::DemandChanged(got))) =
						timeout(Duration::from_millis(100), control.recv()).await
					{
						assert_eq!(got, signal);
						break;
					}
				}
			})
			.await
			.unwrap();
		}
		drop(stream);
		scaler.shutdown().await;
		tasks.shutdown().await;
	}
}

#[derive(Default)]
struct Failures(Arc<AtomicU64>);

impl Recorder for Failures {
	fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
		if key.name() == "aidash_scaling_demand_failures_total" {
			Counter::from_arc(self.0.clone())
		} else {
			Counter::noop()
		}
	}
	fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
		Gauge::noop()
	}
	fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
		Histogram::noop()
	}
}

#[derive(Default)]
struct SlotSource(AtomicBool);

#[async_trait]
impl crate::store::WorkspaceLimits for SlotSource {
	async fn admit(
		&self,
		_: &mut reinhardt::db::orm::AtomicTransaction,
		_: &WorkspaceState,
		_: &WorkspaceState,
		_: DateTime<Utc>,
	) -> Result<()> {
		Ok(())
	}
	fn slots(&self) -> Result<u64> {
		if self.0.load(Ordering::SeqCst) {
			Err(Error::Unavailable("capacity source offline".into()))
		} else {
			Ok(16)
		}
	}
}

// Sever only this clone's client sockets. PostgreSQL and other tests keep their own connections.
async fn interruptible_pool(
	url: &str,
	tasks: &mut JoinSet<()>,
) -> (database::native::Pool, watch::Sender<bool>) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let mut url = reqwest::Url::parse(url).unwrap();
	let upstream = (
		url.host_str().unwrap().to_owned(),
		url.port().unwrap_or(5432),
	);
	url.set_port(Some(listener.local_addr().unwrap().port()))
		.unwrap();
	let (switch, mut outage) = watch::channel(false);
	tasks.spawn(async move {
		let mut links = JoinSet::new();
		loop {
			tokio::select! {
				biased;
				changed = outage.changed() => {
					if changed.is_err() { break; }
					links.shutdown().await;
				}
				Some(_) = links.join_next() => {}
				incoming = listener.accept() => {
					let (mut client,_) = incoming.unwrap();
					if *outage.borrow() { continue; }
					let address = upstream.clone();
					links.spawn(async move {
						let mut pg = TcpStream::connect(address).await.unwrap();
						let _ = tokio::io::copy_bidirectional(&mut client,&mut pg).await;
					});
				}
			}
		}
	});
	let pool = database::runtime::connect(url.as_str(), 4)
		.await
		.unwrap()
		.into_postgres()
		.unwrap()
		.into();
	(pool, switch)
}

#[tokio::test]
async fn push_loss_demand_failure_and_database_partition_are_distinct() {
	use secrecy::ExposeSecret;
	let (fixture, mut db, ws, owner) = workspace().await;
	let recorder = Failures::default();
	let _guard = metrics::set_default_local_recorder(&recorder);
	let mut tasks = JoinSet::new();
	let (pool, cut) = interruptible_pool(&fixture.url, &mut tasks).await;
	db.pool = pool;
	let capacity = Arc::new(SlotSource::default());
	db.limits = Some(capacity.clone());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!(
		"http://{}/api/scaling/worker-demand",
		listener.local_addr().unwrap()
	);
	let (stop, rx) = watch::channel(false);
	let server = http::serve(db.clone(), listener, rx, false);
	tasks.spawn(async move { server.await.unwrap() });
	let client = reqwest::Client::builder()
		.no_proxy()
		.timeout(LIMIT)
		.build()
		.unwrap();
	let demand = async || {
		let mut req = client.get(&url);
		if let Ok(token) = std::env::var("AIDASH_SCALING_TOKEN") {
			req = req.bearer_auth(token);
		}
		req.send().await.unwrap()
	};
	let mut scaler = Scaler::start(&db, None).await;
	let mut push = scaler.rpc("StreamIsActive").await;
	assert!(!read::<ActiveResponse>(&mut push).await.result);
	drop(push);
	scaler.poll(0).await;
	let (auth, other, op, credential) = test_root(async |outside| {
		let conn = Uuid::new_v4().into();
		crate::testing::connect(&db, outside, ws, conn, "mail.example", "send").await;
		let auth = start(&db, outside, ws).await;
		let agent = hire(&db, outside, ws, "second", "Check spelling.").await;
		let (op, other) = db
			.transact(outside, ws, |s, now| {
				Ok((
					approve(s, auth, conn, "mail", now)?,
					create(s, &[agent], now)?,
				))
			})
			.await
			.unwrap();
		let credential = crate::egress::issue(&db, auth).unwrap();
		assert_eq!(
			crate::egress::authenticate(&db, outside, credential.expose_secret())
				.await
				.unwrap(),
			auth
		);
		(auth, other, op, credential)
	})
	.await;
	scaler.poll(2).await;
	assert_eq!(
		demand().await.json::<Value>().await.unwrap()["demand_slots"],
		2
	);
	let mut pending = None;
	for postgres in [false, true] {
		let mut stream = scaler.rpc("StreamIsActive").await;
		assert!(read::<ActiveResponse>(&mut stream).await.result);
		let count = recorder.0.load(Ordering::SeqCst);
		if postgres {
			pending = Some(
				test_root(async |outside| {
					db.transact_task(outside, ws, auth.task_id, |s, now| {
						let msg = s.post_person(
							owner,
							auth.task_id,
							question(auth.run_id, "new evidence", NoticePriority::High),
							now,
						)?;
						let due = now + Span::seconds(1);
						s.task_mut(auth.task_id)?
							.runs
							.get_mut(&auth.run_id)
							.unwrap()
							.lease_expires_at = Some(due);
						Ok((msg.id, due))
					})
					.await
					.unwrap()
				})
				.await,
			);
			cut.send_replace(true);
		} else {
			capacity.0.store(true, Ordering::SeqCst);
		}
		status(stream, "14").await;
		for name in ["IsActive", "GetMetrics"] {
			status(scaler.rpc(name).await, "14").await;
		}
		let response = demand().await;
		assert_eq!(response.status(), 503);
		assert!(
			response
				.json::<Value>()
				.await
				.unwrap()
				.get("demand_slots")
				.is_none()
		);
		let failures = recorder.0.load(Ordering::SeqCst) - count;
		assert!(failures >= 4, "lost demand failures: {failures}");
		eprintln!("postgres_offline={postgres} grpc=14 http=503 failures={failures}");
		if postgres {
			test_root(async |outside| {
				let (_stop, rx) = watch::channel(false);
				assert!(
					single(&db, rx)
						.unwrap()
						.acquire_task_next(outside, ws, other)
						.await
						.is_err()
				);
				assert!(
					db.transact_task(outside, ws, auth.task_id, |s, now| s.dispatch_external(
						auth,
						op,
						CallEffect::Changes,
						now
					))
					.await
					.is_err()
				);
				assert!(
					crate::egress::authenticate(&db, outside, credential.expose_secret())
						.await
						.is_err()
				);
			})
			.await;
			let (_, due) = pending.unwrap();
			tokio::time::sleep((due - Utc::now()).to_std().unwrap_or_default()).await;
			cut.send_replace(false);
		} else {
			capacity.0.store(false, Ordering::SeqCst);
		}
		scaler.poll(2).await;
	}
	let restored = demand().await.json::<Value>().await.unwrap();
	assert_eq!(restored["expired_leases"], 1);
	assert_eq!(restored["ready_runs"], 1);
	test_root(async |outside| {
		assert!(
			crate::egress::authenticate(&db, outside, credential.expose_secret())
				.await
				.is_err()
		);
		db.read_task(outside, ws, auth.task_id, |s, _| {
			assert_eq!(
				s.task(auth.task_id)?.operations[0].state,
				OperationState::Reserved
			);
			Ok(())
		})
		.await
		.unwrap();
		let next = acquire(&db, outside, ws, auth.task_id).await;
		assert_eq!(next.run_id, auth.run_id);
		assert_eq!(next.generation, auth.generation.next().unwrap());
		present_once(&db, outside, next, &[pending.unwrap().0]).await;
		let permit = db
			.transact_task(outside, ws, auth.task_id, |s, now| {
				assert!(
					s.dispatch_external(auth, op, CallEffect::Changes, now)
						.is_err()
				);
				authorize(s, next, op, now)
			})
			.await
			.unwrap();
		confirm(&db, outside, next, op, &permit).await;
		let fresh = acquire(&db, outside, ws, other).await;
		assert_eq!(
			fresh.generation,
			aidash_domain::ExecutionGeneration::FIRST.next().unwrap()
		);
	})
	.await;
	scaler.shutdown().await;
	stop.send_replace(true);
	db.pool.close().await;
	drop(cut);
	tasks.join_all().await;
}

fn artifact() -> NewArtifact {
	NewArtifact {
		id: Uuid::new_v4().into(),
		name: "review.txt".into(),
		sha256: "e".repeat(64),
		size_bytes: 42,
		storage_key: "review/1".into(),
		media_type: "text/plain".into(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
	}
}

async fn positions(db: &Store, outside: &mut OutsideTx, ws: WorkspaceId) -> Vec<i64> {
	db.workspace_tx(outside, ws, async |tx| {
		let mut messages = Messages::rows(tx, ws.get()).await?;
		messages.sort_by_key(|m| m.task_seq);
		let mut seq: Vec<_> = messages.iter().map(|m| m.stream_seq).collect();
		seq.push(RunActivities::rows(tx, ws.get()).await?[0].stream_seq);
		let events = TaskStateEvents::rows(tx, ws.get()).await?;
		assert_eq!(events.len(), 1);
		assert_eq!(
			events[0].stream_seq,
			Tasks::rows(tx, ws.get()).await?[0].stream_seq
		);
		seq.push(events[0].stream_seq);
		assert_eq!(seq.len(), 4);
		assert!(seq[0] > 0 && seq.windows(2).all(|pair| pair[0] < pair[1]));
		Ok(seq)
	})
	.await
	.unwrap()
}

#[tokio::test]
async fn maintenance_from_0008_and_rolling_workers_preserve_inbox_and_bill() {
	use reinhardt::db::{migrations::executor::DatabaseMigrationExecutor, orm::Model};
	let (fixture, db, ws, owner) = workspace().await;
	let (auth, active, ready, attempt, published, seen, unread, due) = test_root(async |outside| {
		let agent = hire(&db, outside, ws, "auditor", "Read.").await;
		db.transact(outside, ws, |s, now| {
			let task = create(s, &[agent.clone(), agent.clone(), agent], now)?;
			let ids: Vec<_> = s.task(task)?.runs.keys().copied().collect();
			let auth = s.acquire(task, ids[0], "waiting", Span::minutes(5), now)?;
			let active = s.acquire(task, ids[1], "running", Span::minutes(5), now)?;
			let attempt = reserve(s, auth, now)?;
			assert!(s.record_usage(attempt, usage(), now)?);
			let published = s.publish(auth, artifact(), None, now)?.reference();
			let seen = s.post_person(
				owner,
				task,
				question(ids[0], "seen", NoticePriority::High),
				now,
			)?;
			s.presented_messages(auth, std::slice::from_ref(&seen), now)?;
			let unread = s.post_person(
				owner,
				task,
				question(ids[0], "pending", NoticePriority::High),
				now,
			)?;
			activity(s, task, auth.run_id, now, "checked")?;
			s.wait_model_retry(auth, Span::seconds(2), now)?;
			Ok((
				auth,
				active,
				ids[2],
				attempt,
				published,
				seen,
				unread,
				s.task(task)?.retry_waits[&auth.run_id],
			))
		})
		.await
		.unwrap()
	})
	.await;
	let (task, run) = (auth.task_id, auth.run_id);
	let (contexts, notices) = test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			Ok((
				TaskRuns::rows(tx, ws.get()).await?,
				RunNotices::rows(tx, ws.get()).await?,
			))
		})
		.await
		.unwrap()
	})
	.await;
	let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
	let graph = aidash_test_infra::migrations::load_cached_migrations(&[root]).await;
	let upgrade = graph
		.migrations
		.iter()
		.find(|m| m.app_label == "execution" && m.name == "0009_core_nats_notices_and_peer_wait")
		.unwrap();
	let mut migrations = DatabaseMigrationExecutor::new(fixture.owner_connection.clone());
	migrations
		.apply_migrations(&graph.migrations)
		.await
		.unwrap();
	assert_eq!(
		migrations
			.rollback_migrations(std::slice::from_ref(upgrade))
			.await
			.unwrap()
			.applied
			.len(),
		1
	);
	// While the database actually has the 0008 schema, write the old bookmark and
	// individual payloads. No new Inbox, retry column or explicit recipient exists.
	let bill = test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			for row in contexts {
				let mut context = row.context_state;
				for name in ["inbox", "peer_wait", "peer_wait_history"] {
					context.as_object_mut().unwrap().remove(name);
				}
				if row.id == run.get() {
					context["board_seen"] = json!([seen.created_at, seen.id]);
					context["retry_wait"] = json!(due);
				}
				TaskRuns::objects()
					.filter(TaskRuns::field_id().eq(row.id))
					.update_fields_with_conn(tx, [TaskRuns::field_context_state().assign(context)])
					.await?;
			}
			assert_eq!(notices.len(), 2);
			for row in notices {
				let mut payload = row.payload;
				payload["excerpt"] = if row.presented_at.is_some() {
					json!("seen")
				} else {
					json!("pending")
				};
				RunNotices::objects()
					.filter(RunNotices::field_id().eq(row.id))
					.update_fields_with_conn(tx, [RunNotices::field_payload().assign(payload)])
					.await?;
			}
			let rows = InferenceAttempts::rows(tx, ws.get()).await?;
			assert_eq!(rows.len(), 1);
			assert_eq!(rows[0].settled_nanocredits, Some(321));
			Ok(rows)
		})
		.await
		.unwrap()
	})
	.await;
	db.pool.close().await;
	assert_eq!(
		migrations
			.apply_migrations(&graph.migrations)
			.await
			.unwrap()
			.applied
			.len(),
		1
	);
	let first = Store::new(fixture.pool().await, db.blobs.clone());
	let seq = test_root(async |outside| {
		first
			.read_task(outside, ws, task, |s, _| {
				let t = s.task(task)?;
				assert_eq!(t.run(active.run_id)?.phase, RunPhase::Running);
				assert_eq!(t.run(ready)?.phase, RunPhase::Ready);
				assert_eq!(t.run(run)?.phase, RunPhase::WaitingForOperation);
				assert_eq!(t.retry_waits[&run], due);
				assert_eq!(t.artifacts[0].reference(), published);
				assert_eq!(t.messages[0].id, seen.id);
				assert_eq!(t.messages[1].id, unread.id);
				assert!(t.messages.iter().all(|m| m.recipient_run_ids.is_empty()));
				let inbox = &t.inboxes[&run];
				assert_eq!(inbox.board_seen, Some((seen.created_at, seen.id)));
				assert_eq!(inbox.contiguous_task_seq, 1);
				assert_eq!(inbox.unread.len(), 1);
				assert_eq!(inbox.unread[0].kind.message_id(), Some(unread.id));
				assert_eq!(inbox.presented[0].kind.message_id(), Some(seen.id));
				check_bill(s, auth, attempt);
				Ok(())
			})
			.await
			.unwrap();
		first
			.workspace_tx(outside, ws, async |tx| {
				let rows = TaskRuns::rows(tx, ws.get()).await?;
				assert_eq!(
					rows.iter()
						.find(|r| r.id == run.get())
						.unwrap()
						.retry_wait_at,
					Some(due)
				);
				assert_eq!(InferenceAttempts::rows(tx, ws.get()).await?, bill);
				Ok(())
			})
			.await
			.unwrap();
		let seq = positions(&first, outside, ws).await;
		tokio::time::sleep((due - Utc::now()).to_std().unwrap_or_default()).await;
		let next = first
			.acquire_task_run(outside, ws, task, run, "upgraded", Span::minutes(2))
			.await
			.unwrap();
		present_once(&first, outside, next, &[unread.id]).await;
		expire(&first, outside, next).await;
		seq
	})
	.await;
	let second = Store::new(fixture.pool().await, db.blobs.clone());
	first.pool.close().await;
	assert!(
		migrations
			.apply_migrations(&graph.migrations)
			.await
			.unwrap()
			.applied
			.is_empty()
	);
	test_root(async |outside| {
		let next = second
			.acquire_task_run(outside, ws, task, run, "rolling", Span::minutes(2))
			.await
			.unwrap();
		assert!(next.generation > auth.generation);
		second
			.transact_task(outside, ws, task, |s, now| {
				assert!(s.turn(next, now)?.is_none_or(|n| n.notices.is_empty()));
				assert!(!s.record_usage(attempt, usage(), now)?);
				let t = s.task(task)?;
				assert_eq!(t.inboxes[&run].presented.len(), 2);
				assert_eq!(t.inboxes[&run].contiguous_task_seq, 2);
				assert_eq!(t.artifacts[0].reference(), published);
				assert!(!t.retry_waits.contains_key(&run));
				check_bill(s, auth, attempt);
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(positions(&second, outside, ws).await, seq);
		second
			.workspace_tx(outside, ws, async |tx| {
				assert_eq!(InferenceAttempts::rows(tx, ws.get()).await?, bill);
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(acquire(&second, outside, ws, task).await.run_id, ready);
	})
	.await;
	second.pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_fences_an_open_gateway_and_racing_writers_but_keeps_receipts() {
	use aidash_application::{egress::test_support::MemoryScopes, workspaces::Settings};
	use aidash_domain::WorkspaceAccessMode;
	use aidash_integrations::egress::{GatewaySettings, TestUpstreams, serve_with_test_upstreams};
	use secrecy::ExposeSecret;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	let (fixture, mut db, ws, owner) = workspace().await;
	let sibling = fixture
		.workspace_in("shared", "sibling")
		.await
		.workspace()
		.unwrap()
		.into();
	let foreign = fixture
		.workspace("foreign")
		.await
		.workspace()
		.unwrap()
		.into();
	let (auth, stale, waiting, paid, late) = test_root(async |outside| {
		let agent = hire(&db, outside, ws, "reviewer", "Read.").await;
		db.transact(outside, ws, |s, now| {
			s.change_settings(
				owner,
				Settings {
					access_mode: Some(WorkspaceAccessMode::Restricted),
					network: Some(aidash_domain::egress::AllowedHosts::package_sources()),
					..Default::default()
				},
				now,
			)?;
			let task = create(s, &[agent.clone(), agent.clone(), agent], now)?;
			let ids: Vec<_> = s.task(task)?.runs.keys().copied().collect();
			let a = s.acquire(task, ids[0], "author", Span::minutes(5), now)?;
			let b = s.acquire(task, ids[1], "previous", Span::milliseconds(1), now)?;
			let c = s.acquire(task, ids[2], "waiting", Span::minutes(5), now)?;
			wait(s, c, 90, now)?;
			let paid = reserve(s, a, now)?;
			assert!(s.record_usage(paid, usage(), now)?);
			let late = reserve(s, b, now)?;
			Ok((a, b, c, paid, late))
		})
		.await
		.unwrap()
	})
	.await;
	let task = auth.task_id;
	let token = crate::egress::issue(&db, auth).unwrap();
	let mut settings = crate::egress::scope(auth);
	settings.allowed_hosts = test_root(async |outside| {
		assert_eq!(
			crate::egress::authenticate(&db, outside, token.expose_secret())
				.await
				.unwrap(),
			auth
		);
		crate::egress::reached(&db, outside, token.expose_secret())
			.await
			.unwrap()
	})
	.await;
	let mut config = CertifiedNats::default_config();
	config["authorization"]["users"]
		.as_array_mut()
		.unwrap()
		.push(json!({"user":"egress-gateway.default.workload.aidash.internal"}));
	let broker = CertifiedNats::start(config, false).await;
	let mut services = JoinSet::new();
	let (publisher, _changes) = bus(&broker, &mut services, SignalRole::Server, 0).await;
	let (_gateway, events) = bus(&broker, &mut services, SignalRole::Egress, 0).await;
	db.signals = Some(Arc::new(tasks_db::signals::Publisher(publisher)));
	// Keep this remote gateway's periodic authority unchanged. Only the real NATS
	// enforcement route can close the tunnel, not local Store revocation or a poll.
	let scopes = Arc::new(MemoryScopes::new(
		token.expose_secret().to_owned(),
		settings,
	));
	let gateway = GatewaySettings::default();
	let (_stop, rx) = watch::channel(false);
	let enforce = crate::egress::enforce(gateway.revocations.clone(), events, rx.clone());
	services.spawn(async move { enforce.await.unwrap() });
	let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = proxy.local_addr().unwrap();
	let routes = TestUpstreams {
		hosts: [("pypi.org".into(), upstream.local_addr().unwrap())].into(),
		..Default::default()
	};
	let serve = serve_with_test_upstreams(proxy, scopes.clone(), gateway, rx, routes);
	services.spawn(async move { serve.await.unwrap() });
	let mut client = TcpStream::connect(address).await.unwrap();
	client
		.write_all(
			format!(
				"CONNECT pypi.org:443 HTTP/1.1\r\nHost: pypi.org:443\r\nProxy-Authorization: Bearer {}\r\n\r\n",
				token.expose_secret()
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	let mut head = vec![];
	timeout(LIMIT, async {
		while !head.ends_with(b"\r\n\r\n") {
			head.push(client.read_u8().await.unwrap());
		}
	})
	.await
	.unwrap();
	assert!(
		head.starts_with(b"HTTP/1.1 200"),
		"{}",
		String::from_utf8_lossy(&head)
	);
	let (mut remote, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
	let checks = scopes.checks();

	let (locked, ready) = oneshot::channel();
	let (release, blocked) = std::sync::mpsc::channel();
	let writer = db.clone();
	let mut revoke = JoinSet::new();
	revoke.spawn(async move {
		test_root(async |outside| {
			writer
				.transact(outside, ws, move |s, now| {
					assert!(s.task(task)?.run(stale.run_id)?.lease_has_expired(now));
					s.remove_member(owner, owner, now)?;
					locked.send(()).unwrap();
					tokio::task::block_in_place(|| blocked.recv_timeout(LIMIT).unwrap());
					Ok(())
				})
				.await
				.unwrap();
		})
		.await
	});
	timeout(LIMIT, ready).await.unwrap().unwrap();
	let mut racing = JoinSet::new();
	let (started, mut entered) = mpsc::channel(4);
	for action in 0..4 {
		let other = db.clone();
		let started = started.clone();
		racing.spawn(async move {
			test_root(async |outside| {
				started.send(()).await.unwrap();
				let result = other
					.transact_task(outside, ws, task, |s, now| {
						match action {
							0 => {
								s.acquire(task, stale.run_id, "successor", Span::minutes(1), now)?;
							}
							1 => {
								s.publish(auth, artifact(), None, now)?;
							}
							2 => {
								s.post_person(
									owner,
									task,
									question(waiting.run_id, "resume", NoticePriority::Urgent),
									now,
								)?;
							}
							_ => {
								assert!(s.record_usage(late, usage(), now)?);
							}
						}
						Ok(())
					})
					.await;
				if action == 3 {
					result.unwrap();
				} else {
					assert!(result.is_err(), "unauthorized update {action}");
				}
			})
			.await
		});
	}
	for _ in 0..4 {
		timeout(LIMIT, entered.recv()).await.unwrap().unwrap();
	}
	let start = Instant::now();
	release.send(()).unwrap();
	revoke.join_all().await;
	timeout(Duration::from_secs(1), async {
		assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
		assert_eq!(remote.read(&mut [0; 1]).await.unwrap(), 0);
	})
	.await
	.expect("revocation did not reach the open tunnel");
	eprintln!("revocation_to_eof_ms={}", start.elapsed().as_millis());
	assert_eq!(checks, scopes.checks());
	timeout(LIMIT, racing.join_all()).await.unwrap();
	test_root(async |outside| {
		assert!(
			crate::egress::authenticate(&db, outside, token.expose_secret())
				.await
				.is_err()
		);
		db.read_task(outside, ws, task, |s, now| {
			assert!(s.access(owner).is_err() && s.admit(auth, now).is_err());
			let t = s.task(task)?;
			assert!(t.artifacts.is_empty() && t.messages.is_empty());
			assert!(t.runs.values().all(|r| r.phase.has_ended()));
			assert_eq!(t.run(stale.run_id)?.execution_generation, stale.generation);
			for (id, original) in [(paid, auth), (late, stale)] {
				let attempt = &s.reservations[&id];
				assert_eq!(attempt.actual_nanocredits, Some(321));
				assert_eq!(
					(attempt.run_id, attempt.execution_generation),
					(original.run_id, original.generation)
				);
			}
			assert_eq!(s.task_spending(task).spent_nanocredits, 642);
			Ok(())
		})
		.await
		.unwrap();
		for other in [sibling, foreign] {
			db.read_workspace(outside, other, |s, _| {
				assert!(s.task(task).is_err());
				assert!(s.reservations.is_empty());
				Ok(())
			})
			.await
			.unwrap();
			assert!(
				db.acquire_task_run(
					outside,
					other,
					task,
					stale.run_id,
					"foreign",
					Span::minutes(1)
				)
				.await
				.is_err()
			);
		}
	})
	.await;
	services.shutdown().await;
}
