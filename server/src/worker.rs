//! Execution Slots and the durable housekeeping pass share only a Store. Neither
//! receives an assignment from a queue. A fresh Pod can start either pass first.
use crate::{Store, database, telemetry};
use aidash_application::{
	Error, OutsideTx, Result, coordination::Outcome, ports::WorkspaceRepository,
};
use aidash_domain::{Message, WorkspaceId, message::Author};
use aidash_harness::{
	Settings, Worker,
	execution::{terminal, upkeep},
};
use aidash_runtime::{
	Supervisor,
	background::Passes,
	maintenance::{self, Maintenance},
	slots::{self, Feed, Slots, Turn},
};
use async_trait::async_trait;
use std::{
	num::{NonZeroU16, NonZeroUsize},
	sync::Arc,
	time::Duration,
};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

mod binding;
pub use binding::{brokered, install_credential_broker};
pub(crate) use binding::{is_issued, origins, plugin_package};
mod pod_tools;
mod scratch;
pub(crate) use scratch::{read as read_private, volume};
mod tools;
pub(crate) use tools::shared_files;

pub(crate) struct Runtime {
	store: Store,
	clients: aidash_integrations::keyless::Clients,
	keyless: aidash_application::provider_access::KeylessAccess,
	slots: Semaphore,
	capacity: NonZeroU16,
	drain: watch::Receiver<bool>,
}

impl Runtime {
	fn occupied(&self) -> u64 {
		u64::from(self.capacity.get()).saturating_sub(self.slots.available_permits() as u64)
	}
}

/// For the tools that an External Agent calls through this process, which executes no Run itself.
pub(crate) fn host(store: &Store) -> Result<Runtime> {
	let (_stopped, drain) = watch::channel(false);
	Ok(Runtime {
		store: store.clone(),
		clients: aidash_integrations::clients()?,
		keyless: origins()?,
		slots: Semaphore::new(0),
		capacity: NonZeroU16::MIN,
		drain,
	})
}

fn permitted_slots(configured: NonZeroU16, limit: u64) -> Result<NonZeroU16> {
	let available = u16::try_from(limit).unwrap_or(u16::MAX);
	NonZeroU16::new(configured.get().min(available))
		.ok_or_else(|| Error::Unavailable("No Worker Slots available".into()))
}

pub async fn run(store: Store, stopping: watch::Sender<bool>) -> crate::Result<()> {
	let count: NonZeroU16 = std::env::var("AIDASH_WORKER_SLOTS")
		.unwrap_or_else(|_| "1".into())
		.parse()
		.map_err(|_| Error::Invalid("AIDASH_WORKER_SLOTS must be a positive integer".into()))?;
	let count = match &store.limits {
		Some(limits) => permitted_slots(count, limits.slots()?)?,
		None => count,
	};
	let mut supervisor = workers(store, count)?;
	// Bootstrap signals this same channel when a required service fails.
	// End the Worker through the normal drain path in either direction.
	let mut services = stopping.subscribe();
	supervisor.spawn_service("distribution", async move {
		let _ = services.wait_for(|stop| *stop).await;
		Ok(())
	});
	supervisor
		.run_until_signal(move || {
			stopping.send_replace(true);
		})
		.await?;
	Ok(())
}

/// How long a Worker that is gone keeps its Runs, unless `AIDASH_WORKER_LEASE_SECONDS` says
/// otherwise. A Worker renews three times in that.
const LEASE: Duration = Duration::from_secs(30);
/// A shorter one would run out while a renewal waits for the Tenant.
const SHORTEST_LEASE: Duration = Duration::from_secs(15);

fn lease(configured: Option<&str>) -> Result<Duration> {
	let Some(seconds) = configured else {
		return Ok(LEASE);
	};
	seconds
		.parse()
		.ok()
		.map(Duration::from_secs)
		.filter(|lease| *lease >= SHORTEST_LEASE)
		.ok_or_else(|| {
			Error::Invalid(format!(
				"AIDASH_WORKER_LEASE_SECONDS must be an integer of at least {}",
				SHORTEST_LEASE.as_secs()
			))
		})
}

fn configured_lease() -> Result<Duration> {
	match std::env::var("AIDASH_WORKER_LEASE_SECONDS") {
		Ok(seconds) => lease(Some(&seconds)),
		Err(std::env::VarError::NotPresent) => lease(None),
		Err(error) => Err(Error::Invalid(error.to_string())),
	}
}

fn executor(
	store: &Store,
	runtime: Arc<Runtime>,
	drain: watch::Receiver<bool>,
) -> Result<Arc<Worker<Store>>> {
	let steps_per_slot = std::env::var("AIDASH_WORKER_STEPS_PER_SLOT")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or_else(|| NonZeroU16::new(64).unwrap());
	Ok(Arc::new(Worker::new(
		Arc::new(store.clone()),
		runtime,
		Arc::new(store.clone()),
		Settings {
			worker_id: Uuid::new_v4().to_string(),
			lease: configured_lease()?,
			steps_per_slot,
		},
		drain,
	)?))
}

/// One Worker with one Slot, as [`run`] starts it.
#[cfg(test)]
pub(crate) fn single(
	store: &Store,
	drain: tokio::sync::watch::Receiver<bool>,
) -> Result<Arc<Worker<Store>>> {
	let runtime = Runtime {
		slots: Semaphore::new(1),
		..host(store)?
	};
	executor(store, Arc::new(runtime), drain)
}

fn workers(store: Store, count: NonZeroU16) -> Result<Supervisor> {
	let mut supervisor = Supervisor::new(Duration::from_secs(60));
	let slots = Semaphore::new(usize::from(count.get()));
	let drain = supervisor.stop_receiver();
	let runtime = Arc::new(Runtime {
		store: store.clone(),
		clients: aidash_integrations::clients()?,
		keyless: origins()?,
		slots,
		capacity: count,
		drain: drain.clone(),
	});
	let worker = executor(&store, runtime.clone(), drain.clone())?;
	let pool = Arc::new(Pool { worker, runtime });
	let feed = Feed::new(Duration::from_millis(500), count.get().into());
	for _ in 0..count.get() {
		let (feed, pool, drain) = (feed.clone(), pool.clone(), drain.clone());
		supervisor.spawn_worker(
			"execution",
			database::run_service("execution", move |outside| {
				Box::pin(slots::run(
					outside,
					feed.clone(),
					pool.clone(),
					drain.clone(),
				))
			}),
		);
	}
	// Timers, stalled leases and terminal deliveries must progress even if
	// inference occupies every Slot.
	let jobs = Arc::new(store);
	supervisor.spawn_worker(
		"maintenance",
		database::run_service("maintenance", move |outside| {
			Box::pin(maintenance::run(
				outside,
				Passes::new("maintenance", Duration::from_secs(1)),
				jobs.clone(),
				NonZeroUsize::new(usize::from(count.get())).unwrap(),
				drain.clone(),
			))
		}),
	);
	Ok(supervisor)
}

/// All Slots of this process.
struct Pool {
	worker: Arc<Worker<Store>>,
	runtime: Arc<Runtime>,
}

#[async_trait]
impl Slots for Pool {
	async fn acquirable(&self, outside: &mut OutsideTx) -> Result<Vec<(WorkspaceId, u64)>> {
		self.runtime.store.acquirable(outside).await
	}

	async fn serve(&self, outside: &mut OutsideTx, turn: Turn) -> Result<()> {
		let _busy = self
			.runtime
			.slots
			.acquire()
			.await
			.map_err(|_| Error::Unavailable("Worker draining".into()))?;
		if let Some(limits) = &self.runtime.store.limits
			&& self.runtime.occupied() > limits.slots()?
		{
			return Ok(());
		}
		let taken = self.worker.take_next(outside, turn.workspace()).await;
		// From here on the scans see the Run at work.
		drop(turn);
		let Some(taken) = taken? else {
			return Ok(());
		};
		// The repository fences cancellation and membership changes on
		// every heartbeat and immediately before a commit.
		let (_interrupt, rx) = watch::channel(None);
		self.worker.execute_taken(outside, taken, rx).await?;
		Ok(())
	}
}

#[async_trait]
impl Maintenance for Store {
	async fn due(&self, outside: &mut OutsideTx) -> Result<Vec<WorkspaceId>> {
		let mut due = if telemetry::should_sample_metrics() {
			let (due, census) = self.survey(outside).await?;
			telemetry::runs::record_census(&census);
			due
		} else {
			self.actionable(outside).await?
		};
		due.extend(self.with_expired_texts(outside).await?);
		Ok(due)
	}

	async fn maintain(&self, outside: &mut OutsideTx, ws: WorkspaceId) -> Result<()> {
		let pending = upkeep::keep_up(outside, self, ws).await?;
		for id in pending {
			terminal::deliver(outside, self, self, self, ws, id).await?;
		}
		self.forget_expired_texts(outside, ws).await?;
		crate::resources::advance(self, outside, ws).await
	}
}

#[async_trait]
impl terminal::OutcomeSink for Store {
	async fn deliver(&self, outside: &mut OutsideTx, outcome: Outcome) -> Result<()> {
		let id = outcome.task.id;
		self.transact(outside, outcome.task.workspace_id, move |state, now| {
			if state.task(id)?.outcome().is_none() {
				return Ok(());
			}
			if state.task(id)?.outcome().as_ref() != Some(&outcome) {
				return Err(Error::Conflict("Task outcome changed".into()));
			}
			// The Task id reserves one notification in the Requester's durable
			// thread, so loss of the acknowledgement cannot duplicate delivery.
			let message_id = id.get().into();
			let task = state.task_mut(id)?;
			if !task
				.messages
				.iter()
				.any(|m| m.id == message_id && m.author == Author::System)
			{
				let (body, artifact_refs) = outcome
					.deliverable
					.map(|c| (c.answer_text, c.artifact_versions))
					.unwrap_or_else(|| (format!("Task {}", outcome.task.status), Vec::new()));
				task.messages.push(Message {
					id: message_id,
					workspace_id: outcome.task.workspace_id,
					task_id: id,
					author: Author::System,
					reply_to_id: None,
					board_kind: None,
					body,
					artifact_refs,
					claim_id: None,
					created_at: now,
				});
			}
			Ok(())
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::test_root;
	use aidash_application::provider_access::KeylessAccess;
	use aidash_domain::{
		RunPhase,
		ids::{ConnectionId, IdentityId, WorkspaceId},
		task::{GoalText, NewTask, TaskLimits},
	};

	#[test]
	fn configured_slots_respect_the_process_limit() {
		let requested = NonZeroU16::new(8).unwrap();
		assert!(permitted_slots(requested, 0).is_err());
		assert_eq!(permitted_slots(requested, 3).unwrap().get(), 3);
		assert_eq!(permitted_slots(requested, u64::MAX).unwrap(), requested);
	}

	#[test]
	fn a_lease_lasts_30_seconds_unless_a_valid_one_is_configured() {
		assert_eq!(lease(None).unwrap(), Duration::from_secs(30));
		assert_eq!(lease(Some("15")).unwrap(), Duration::from_secs(15));
		assert_eq!(lease(Some("120")).unwrap(), Duration::from_secs(120));
		for refused in ["14", "0", "", "-30", "30s"] {
			assert!(lease(Some(refused)).is_err(), "{refused:?}");
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_cold_worker_delivers_a_terminal_task_once_and_drains() {
		let (_database, store, ws, person) = crate::testing::workspace().await;
		let id = test_root(async |outside| {
			let agent =
				crate::testing::hire(&store, outside, ws, "delivery", "Deliver the answer.").await;
			let id = store
				.transact(outside, ws, |state, now| {
					state.start_task(
						NewTask {
							id: Uuid::new_v4().into(),
							workspace_id: ws,
							requester: person,
							title: "Example".into(),
							goal: GoalText::parse("Report your result.")?,
							limits: TaskLimits {
								initial_participants: 1,
								..Default::default()
							},
							duty_event_id: None,
						},
						&[agent],
						now,
					)
				})
				.await
				.unwrap();
			store
				.transact(outside, ws, |state, now| state.stop_task(id, person, now))
				.await
				.unwrap();
			let demand = store.worker_demand(outside).await.unwrap();
			assert_eq!((demand.ready_runs, demand.active_runs), (0, 0));
			assert_eq!((demand.undelivered_outcomes, demand.demand_slots), (1, 1));
			id
		})
		.await;
		let worker = workers(store.clone(), NonZeroU16::MIN).unwrap();
		let drained = worker.run(async {
			loop {
				let delivered = test_root(async |outside| {
					store
						.transact(outside, ws, |state, _| {
							Ok(state.task(id)?.delivered_at.is_some())
						})
						.await
						.unwrap()
				})
				.await;
				if delivered {
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		});
		tokio::time::timeout(Duration::from_secs(30), drained)
			.await
			.unwrap()
			.unwrap();
		test_root(async |outside| {
			assert!(
				!terminal::deliver(outside, &store, &store, &store, ws, id)
					.await
					.unwrap()
			);
			let count = store
				.transact(outside, ws, |state, _| {
					Ok(state
						.task(id)?
						.messages
						.iter()
						.filter(|m| m.author == Author::System && m.id.get() == id.get())
						.count())
				})
				.await
				.unwrap();
			assert_eq!(count, 1);
			assert_eq!(store.worker_demand(outside).await.unwrap().demand_slots, 0);
		})
		.await;
	}

	/// One attempt of an Agent on `model`, whose answer asks a person which page is meant.
	async fn ask_which_page(
		store: &Store,
		(ws, person): (WorkspaceId, IdentityId),
		(model, connection): (serde_json::Value, Option<ConnectionId>),
		keyless: KeylessAccess,
	) {
		use aidash_application::registry::AgentDraft;
		use aidash_domain::AgentEngine;
		let (_stop, drain) = watch::channel(false);
		let runtime = Arc::new(Runtime {
			drain: drain.clone(),
			capacity: NonZeroU16::MIN,
			store: store.clone(),
			clients: aidash_integrations::clients().unwrap(),
			slots: Semaphore::new(1),
			keyless,
		});
		let worker = executor(store, runtime, drain).unwrap();
		test_root(async |outside| {
			let agent = crate::testing::in_tenant(store, outside, ws, |state, now| {
				let model = serde_json::from_value(model)?;
				let model = state.register_model(person, "test".into(), model, connection, now)?;
				state.save_agent(
					person,
					AgentDraft {
						name: "Peer".into(),
						description: "Asks when a request is not clear.".into(),
						instructions: "Clarify the request.".into(),
						engine: AgentEngine::InternalModel { model_id: model.id },
						skill_ids: Vec::new(),
						plugin_ids: Vec::new(),
						removed_default_tools: ["file_save".into(), "retire".into()].into(),
					},
					now,
				)
			})
			.await;
			let task = store
				.transact(outside, ws, |state, now| {
					state.start_task(
						NewTask {
							id: Uuid::new_v4().into(),
							workspace_id: ws,
							requester: person,
							title: "Check".into(),
							goal: GoalText::parse("Check the page.")?,
							limits: TaskLimits {
								initial_participants: 1,
								..Default::default()
							},
							duty_event_id: None,
						},
						&[agent],
						now,
					)
				})
				.await
				.unwrap();
			let (_interrupt, rx) = watch::channel(None);
			let (auth, phase) = worker.execute_next(outside, ws, rx).await.unwrap().unwrap();
			assert_eq!(phase, RunPhase::WaitingForHuman);
			store
				.transact(outside, ws, |state, _| {
					let saved = state.task(task)?;
					assert!(
						saved.messages.iter().any(
							|m| m.body == "Which page?" && m.author == Author::Run(auth.run_id)
						)
					);
					let charge = state.reservations.values().next().unwrap();
					assert_eq!(charge.execution_generation, auth.generation);
					assert_eq!(
						state.inference_usage[&charge.attempt_id].input_tokens,
						Some(20)
					);
					Ok(())
				})
				.await
				.unwrap();
		})
		.await;
	}

	/// So it is on Cloud and Dedicated, where the Worker may read no key of a Tenant.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_run_spends_a_key_that_a_broker_keeps() {
		use crate::testing::{connect, tenant_of};
		use aidash_application::registry::INFERENCE;
		use aidash_capability::workspace_secret::SecretSubject;
		use serde_json::json;
		let (_db, mut store, ws, person) = crate::testing::workspace().await;
		let connection = ConnectionId::from(Uuid::new_v4());
		let tenant = test_root(async |outside| {
			let host = "api.anthropic.com";
			connect(&store, outside, ws, connection, host, INFERENCE).await;
			tenant_of(&store, outside, ws).await
		})
		.await;
		let question = json!({
			"type": "tool_use", "id": "ask", "name": "human_request",
			"input": {"question": "Which page?"},
		});
		let answers = vec![(question, "tool_use")];
		let anthropic =
			crate::identity::BrokeredAnthropic::install(&mut store, tenant, answers).await;
		let model = json!({
			"provider": "anthropic", "model_id": "claude-opus-5-6",
			"endpoint": "https://api.anthropic.com/v1", "provider_credential": "anthropic",
			"context_window": 200_000, "provider_max_output_tokens": 4_096,
			"modalities": ["text"], "cost": {},
		});
		let paid = (model, Some(connection));
		ask_which_page(&store, (ws, person), paid, KeylessAccess::default()).await;
		anthropic.assert_forwarded(
			tenant,
			connection,
			1,
			|subject| matches!(subject, SecretSubject::Run(run) if run.workspace_id == ws.get()),
		);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_real_keyless_attempt_uses_the_admitted_run_and_yields_on_a_question() {
		use aidash_domain::keyless::PermittedOrigins;
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
		use serde_json::json;
		let (_db, store, ws, person) = crate::testing::workspace().await;
		let upstream = MockServiceWorker::new();
		let args = json!({"question":"Which page?"}).to_string();
		upstream.handle(
			rest::post("/chat/completions").respond(MockResponse::json(json!({
				"id":"answer","model":"sample","object":"chat.completion","created":1,
				"choices":[{"index":0,"finish_reason":"tool_calls","message":{
					"role":"assistant","content":null,"tool_calls":[{
						"id":"ask","type":"function","function":{"name":"human_request","arguments":args}
					}]
				}}],
				"usage":{"prompt_tokens":20,"completion_tokens":10,"total_tokens":30,"cost":0}
			}))),
		);
		upstream.start().await;
		let endpoint = upstream.url();
		let origins = PermittedOrigins::parse([&endpoint]).unwrap();
		let model = json!({
			"provider":"openai_compatible", "model_id":"sample",
			"endpoint":endpoint, "context_window":65536, "provider_max_output_tokens":1024,
			"modalities":["text"], "cost":{}, "streaming":false
		});
		let keyless = KeylessAccess::permitting(origins);
		ask_which_page(&store, (ws, person), (model, None), keyless).await;
		let calls = upstream.all_calls();
		assert_eq!(calls.len(), 1);
		let body = calls[0].body_json::<serde_json::Value>().unwrap();
		let names = body["tools"]
			.as_array()
			.unwrap()
			.iter()
			.map(|item| item["function"]["name"].as_str().unwrap())
			.collect::<Vec<_>>();
		assert!(names.contains(&"human_request"));
		assert!(!names.contains(&"retire") && !names.contains(&"file_save"));
	}

	/// Every Slot does this before each model call, also while others change the Tenant.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn an_attempt_is_bound_without_waiting_for_the_tenant() {
		use aidash_harness::Runtime as _;
		let (_db, store, ws, person) = crate::testing::workspace().await;
		let run = test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "peer", "Check the page.").await;
			store
				.transact(outside, ws, |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Check".into(),
						goal: GoalText::parse("Check the page.")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)?;
					Ok(state.task(task)?.runs[&run].clone())
				})
				.await
				.unwrap()
		})
		.await;
		let (_stop, drain) = watch::channel(false);
		let runtime = Runtime {
			drain,
			capacity: NonZeroU16::MIN,
			store: store.clone(),
			clients: aidash_integrations::clients().unwrap(),
			slots: Semaphore::new(1),
			keyless: Default::default(),
		};
		let rival = crate::testing::rival(&store, ws).await;
		let binding = test_root(async |outside| {
			let bound = runtime.bind(outside, &run, Uuid::new_v4().into());
			tokio::time::timeout(Duration::from_secs(20), bound).await
		})
		.await
		.expect("waited for the lock of the Tenant")
		.unwrap();
		assert_eq!(binding.route.model, "Local");
		assert!(binding.instructions.starts_with("Check the page."));
		rival.rollback().await.unwrap();
	}
}
