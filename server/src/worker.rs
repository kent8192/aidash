use crate::{
	Store, database,
	store::demand::{Candidate, CandidateTarget, Cursor},
	telemetry,
};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::Outcome,
	task_group::{IsolatedOutput, spawn_isolated_root},
};
use aidash_domain::{
	Message, RunAuthority, TaskId, TenantId, WorkspaceId, message::Author, notice::Interrupt,
};
use aidash_harness::{
	Runtime as _, Settings, Worker,
	execution::{terminal, upkeep},
};
use aidash_integrations::nats::{SignalBus, WakeEvent, WorkReadySignal};
use aidash_runtime::{Supervisor, background::Passes, maintenance::Maintenance};
use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
	collections::{BTreeMap, BTreeSet},
	num::NonZeroU16,
	sync::Arc,
	time::Duration,
};
use tokio::sync::{Semaphore, mpsc, watch};
use uuid::Uuid;

mod binding;
pub use binding::{brokered, install_credential_broker};
pub(crate) use binding::{is_issued, origins, plugin_package};
mod execution_pods;
pub(crate) mod pod_tools;
#[cfg(test)]
mod required_checks_tests;
pub(crate) mod scratch;
pub(crate) use scratch::{checkpoint_quota, read as read_private, volume};
mod tools;
pub(crate) use tools::shared_files;

pub(crate) struct Runtime {
	store: Store,
	clients: aidash_integrations::keyless::Clients,
	keyless: aidash_application::provider_access::KeylessAccess,
	slots: Arc<Semaphore>,
	capacity: NonZeroU16,
	drain: watch::Receiver<bool>,
}

impl Runtime {
	fn occupied(&self) -> u64 {
		u64::from(self.capacity.get()).saturating_sub(self.slots.available_permits() as u64)
	}

	/// How many Slots may take a Run now. The distribution can lower the limit at any time.
	fn openings(&self) -> Result<usize> {
		let free = self.free_slots();
		let allowed = match &self.store.limits {
			Some(limits) => limits.slots()?.saturating_sub(self.occupied()),
			None => free,
		};
		Ok(free.min(allowed) as usize)
	}
}

/// For the tools that an External Agent calls through this process, which executes no Run itself.
pub(crate) fn host(store: &Store) -> Result<Runtime> {
	let (_stopped, drain) = watch::channel(false);
	Ok(Runtime {
		store: store.clone(),
		clients: aidash_integrations::clients()?,
		keyless: origins()?,
		slots: Arc::new(Semaphore::new(0)),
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
	run_with_signals(store, stopping, None, None).await
}

pub(crate) async fn run_with_signals(
	store: Store,
	stopping: watch::Sender<bool>,
	bus: Option<SignalBus>,
	events: Option<mpsc::Receiver<WakeEvent>>,
) -> crate::Result<()> {
	let count: NonZeroU16 = std::env::var("AIDASH_WORKER_SLOTS")
		.unwrap_or_else(|_| "1".into())
		.parse()
		.map_err(|_| Error::Invalid("AIDASH_WORKER_SLOTS must be a positive integer".into()))?;
	let count = match &store.limits {
		Some(limits) => permitted_slots(count, limits.slots()?)?,
		None => count,
	};
	let mut supervisor = workers(store, count, bus, events)?;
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
/// otherwise. A Worker renews it at least three times in that.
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
	let retry = match std::env::var("AIDASH_CHECKPOINT_RETRY_SECONDS") {
		Ok(value) => value
			.parse()
			.ok()
			.map(Duration::from_secs)
			.filter(|retry| *retry <= aidash_domain::CheckpointPolicy::MAX_RETRY)
			.ok_or_else(|| {
				Error::Invalid(format!(
					"AIDASH_CHECKPOINT_RETRY_SECONDS must be an integer from 0 to {}",
					aidash_domain::CheckpointPolicy::MAX_RETRY.as_secs()
				))
			})?,
		Err(std::env::VarError::NotPresent) => aidash_domain::CheckpointPolicy::default().retry,
		Err(error) => return Err(Error::Invalid(error.to_string())),
	};
	let quota = scratch::checkpoint_quota()?;
	scratch::checkpoint_interval()?;
	crate::execution_pods::configured_idle_grace()?;
	crate::egress::packages::cache_policy()?;
	let steps_per_slot = std::env::var("AIDASH_WORKER_STEPS_PER_SLOT")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or_else(|| NonZeroU16::new(64).unwrap());
	Ok(Arc::new(
		Worker::new(
			// The harness publishes Run transitions through this repository. Runtime
			// tools and Scratch Storage below keep their Work connections.
			Arc::new(store.for_control()),
			runtime,
			Arc::new(store.clone()),
			Arc::new(execution_pods::WorkerExecutionPods::new(store.clone())),
			Settings {
				worker_id: Uuid::new_v4().to_string(),
				lease: configured_lease()?,
				steps_per_slot,
			},
			drain,
		)?
		.with_checkpoint_retry(retry)
		.with_checkpoint_quota(quota),
	))
}

/// One Worker with one Slot, as [`run`] starts it.
#[cfg(test)]
pub(crate) fn single(
	store: &Store,
	drain: tokio::sync::watch::Receiver<bool>,
) -> Result<Arc<Worker<Store>>> {
	let runtime = Runtime {
		slots: Arc::new(Semaphore::new(1)),
		..host(store)?
	};
	executor(store, Arc::new(runtime), drain)
}

fn worker_slots(
	configured: NonZeroU16,
	admission: &database::admission::StepAdmission,
) -> Result<NonZeroU16> {
	permitted_slots(configured, admission.steps() as u64)
}

fn workers(
	store: Store,
	count: NonZeroU16,
	bus: Option<SignalBus>,
	events: Option<mpsc::Receiver<WakeEvent>>,
) -> Result<Supervisor> {
	let configured = count;
	let count = worker_slots(configured, &store.admission)?;
	tracing::info!(
		configured = configured.get(),
		effective = count.get(),
		work = store.pool.usage().max,
		weight = store.admission.weight(),
		work_steps = store.admission.work_steps(),
		memory_bytes = store.admission.memory().ceiling_bytes(),
		"Worker Step Admission"
	);
	let mut supervisor = Supervisor::new(Duration::from_secs(60));
	let slots = Arc::new(Semaphore::new(usize::from(count.get())));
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
	let routes = Arc::new(Routes {
		bus,
		..Routes::default()
	});
	let (wake, inbox) = mpsc::channel(1024);
	if let Some(events) = events {
		supervisor.spawn_worker(
			"signals",
			listen(runtime.clone(), routes.clone(), events, wake, drain),
		);
	}
	let inbox = Arc::new(tokio::sync::Mutex::new(inbox));
	supervisor.spawn_worker(
		"execution",
		database::run_service("execution", move |outside| {
			Box::pin(coordinate(
				outside,
				worker.clone(),
				runtime.clone(),
				routes.clone(),
				inbox.clone(),
			))
		}),
	);
	Ok(supervisor)
}

const RECOVERY: Duration = Duration::from_millis(500);

struct Active {
	auth: RunAuthority,
	news: watch::Sender<u64>,
	interrupt: watch::Sender<Option<Interrupt>>,
}

#[derive(Default)]
struct Routes {
	bus: Option<SignalBus>,
	runs: std::sync::Mutex<BTreeMap<Uuid, Active>>,
}

impl Routes {
	fn change(&self, change: impl FnOnce(&mut BTreeMap<Uuid, Active>)) {
		let mut runs = self.runs.lock().unwrap();
		change(&mut runs);
		if let Some(bus) = &self.bus {
			bus.set_active_runs(runs.keys().copied());
		}
	}

	fn route(&self, store: &Store, event: WakeEvent) {
		let runs = self.runs.lock().unwrap();
		let notify = |run: &Active| {
			run.news
				.send_modify(|version| *version = version.wrapping_add(1))
		};
		match event {
			WakeEvent::RunNews(hint) => {
				if let Some(run) = runs.get(&hint.run_id)
					&& run.auth.workspace_id.get() == hint.workspace_id
					&& run.auth.task_id.get() == hint.task_id
				{
					notify(run);
				}
			}
			WakeEvent::Enforcement(hint) => {
				store.revocations.revoke(
					hint.workspace_id.into(),
					hint.run_id.into(),
					hint.execution_generation,
				);
				if let Some(run) = runs.get(&hint.run_id)
					&& run.auth.workspace_id.get() == hint.workspace_id
					&& run.auth.task_id.get() == hint.task_id
					&& run.auth.generation == hint.execution_generation
				{
					run.interrupt.send_replace(Some(hint.cause));
				}
			}
			WakeEvent::RecheckPostgres => runs.values().for_each(notify),
			_ => {}
		}
	}

	fn capacity(&self, free: usize, relay: Option<WorkReadySignal>) {
		if let Some(bus) = &self.bus {
			bus.set_free_slots(free);
			if let Some(signal) = relay {
				bus.relay_remaining_work(signal);
			}
		}
	}
}

async fn listen(
	runtime: Arc<Runtime>,
	routes: Arc<Routes>,
	mut events: mpsc::Receiver<WakeEvent>,
	wake: mpsc::Sender<Option<WorkReadySignal>>,
	mut drain: watch::Receiver<bool>,
) -> Result<()> {
	while !*drain.borrow() {
		let event = tokio::select! {
			_ = drain.changed() => break,
			event = events.recv() => event,
		};
		let Some(event) = event else {
			let _ = drain.wait_for(|stop| *stop).await;
			break;
		};
		match event {
			WakeEvent::WorkReady(hint) => {
				let free = runtime.free_slots() as usize;
				if free == 0 || wake.try_send(Some(hint)).is_err() {
					routes.capacity(free, Some(hint));
				}
			}
			WakeEvent::RecheckPostgres => {
				routes.route(&runtime.store, event);
				let _ = wake.try_send(None);
			}
			_ => routes.route(&runtime.store, event),
		}
	}
	Ok(())
}

/// How many Slots of this process are about to take a Run of each Task. A Slot can wait long for the
/// Tenant, and every scan until then still counts its Run. Nobody else may go for the same one.
#[derive(Clone, Default)]
struct Acquiring(Arc<std::sync::Mutex<BTreeMap<TaskId, u64>>>);

struct Turn {
	task: TaskId,
	acquiring: Acquiring,
}

impl Acquiring {
	fn counts(&self) -> std::sync::MutexGuard<'_, BTreeMap<TaskId, u64>> {
		self.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	fn begin(&self, task: TaskId) -> Turn {
		*self.counts().entry(task).or_default() += 1;
		Turn {
			task,
			acquiring: self.clone(),
		}
	}
}

impl Drop for Turn {
	fn drop(&mut self) {
		let mut counts = self.acquiring.counts();
		if let Some(count) = counts.get_mut(&self.task) {
			*count -= 1;
			if *count == 0 {
				counts.remove(&self.task);
			}
		}
	}
}

#[derive(Default)]
struct FairShare {
	sequence: u64,
	tenants: BTreeMap<TenantId, u64>,
	workspaces: BTreeMap<WorkspaceId, u64>,
	tasks: BTreeMap<TaskId, u64>,
}

struct Assignment {
	jobs: Vec<WorkReadySignal>,
	relay: Option<WorkReadySignal>,
}

impl FairShare {
	/// `acquiring` is who was about to take a Run when the scan began.
	fn assign(
		&mut self,
		candidates: &[Candidate],
		acquiring: &BTreeMap<TaskId, u64>,
		free: usize,
	) -> Assignment {
		let mut queue: Vec<_> = candidates
			.iter()
			.filter_map(|row| {
				let CandidateTarget::Task(task) = row.target else {
					return None;
				};
				let taken = acquiring.get(&task).copied().unwrap_or_default();
				let count = row.units.acquirable_runs().saturating_sub(taken);
				(count > 0).then_some((row, task, count))
			})
			.collect();
		let mut selected = Vec::new();
		while selected.len() < free && !queue.is_empty() {
			let index = (0..queue.len())
				.min_by_key(|&i| {
					let (row, task, _) = queue[i];
					(
						self.tenants.get(&row.tenant),
						self.workspaces.get(&row.workspace),
						self.tasks.get(&task),
						row.oldest_wait,
					)
				})
				.unwrap();
			let (row, task, count) = &mut queue[index];
			self.sequence += 1;
			self.tenants.insert(row.tenant, self.sequence);
			self.workspaces.insert(row.workspace, self.sequence);
			self.tasks.insert(*task, self.sequence);
			selected.push(WorkReadySignal {
				tenant_id: row.tenant.get(),
				workspace_id: row.workspace.get(),
				task_id: task.get(),
			});
			*count -= 1;
			if *count == 0 {
				queue.swap_remove(index);
			}
		}
		let relay = if selected.len() == free && free != 0 {
			queue
				.first()
				.map(|(row, task, _)| WorkReadySignal {
					tenant_id: row.tenant.get(),
					workspace_id: row.workspace.get(),
					task_id: task.get(),
				})
				.or_else(|| selected.last().copied())
		} else {
			None
		};
		Assignment {
			jobs: selected,
			relay,
		}
	}
}

async fn execute_slot(
	outside: &mut OutsideTx,
	worker: Arc<Worker<Store>>,
	routes: Arc<Routes>,
	workspace: WorkspaceId,
	turn: Turn,
) -> Result<bool> {
	let acquired = worker
		.acquire_task_next(outside, workspace, turn.task)
		.await;
	// From here on the scans see the Run at work.
	drop(turn);
	let Some((auth, start)) = acquired? else {
		return Ok(false);
	};
	let (news, rx) = watch::channel(0);
	let (interrupt, stop) = watch::channel(None);
	routes.change(|runs| {
		runs.insert(
			auth.run_id.get(),
			Active {
				auth,
				news,
				interrupt,
			},
		);
	});
	let sessions = pod_tools::PluginLease(auth);
	let outcome = worker
		.execute_acquired(outside, auth, start, stop, rx)
		.await;
	routes.change(|runs| {
		if runs
			.get(&auth.run_id.get())
			.is_some_and(|run| run.auth.generation == auth.generation)
		{
			runs.remove(&auth.run_id.get());
		}
	});
	sessions.close(outside).await;
	outcome.map(|_| true)
}

async fn coordinate(
	outside: &mut OutsideTx,
	worker: Arc<Worker<Store>>,
	runtime: Arc<Runtime>,
	routes: Arc<Routes>,
	inbox: Arc<tokio::sync::Mutex<mpsc::Receiver<Option<WorkReadySignal>>>>,
) -> Result<()> {
	let mut drain = runtime.drain.clone();
	let recovery = runtime.store.for_recovery();
	let mut inbox = inbox.lock().await;
	let mut slots = FuturesUnordered::new();
	let mut maintenance = FuturesUnordered::new();
	let mut fair = FairShare::default();
	let acquiring = Acquiring::default();
	let mut cursor = Cursor::default();
	let mut tick = tokio::time::interval(RECOVERY);
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	let mut refresh = tokio::time::Instant::now();
	let mut next_package_sweep = tokio::time::Instant::now() + Duration::from_secs(3600);
	let mut passes = Passes::new("execution", RECOVERY);
	let mut listening = true;
	while !*drain.borrow() {
		routes.capacity(runtime.free_slots() as usize, None);
		let hint = tokio::select! {
			_ = drain.changed() => break,
			_ = tick.tick() => None,
			event = inbox.recv(), if listening => match event {
				Some(hint) => hint,
				None => { listening = false; continue; }
			},
			Some(done) = maintenance.next(), if !maintenance.is_empty() => {
				let done: IsolatedOutput<Result<()>> = done;
				if let Err(error) = done.value { tracing::warn!(%error,"Worker maintenance failed"); }
				continue;
			},
			Some(done) = slots.next(), if !slots.is_empty() => {
				let done: IsolatedOutput<Result<bool>> = done;
				match done.value {
					Ok(true) => None,
					Ok(false) => continue,
					Err(error) => { tracing::warn!(%error,"Worker Slot failed"); continue; }
				}
			}
		};
		let free = runtime.free_slots() as usize;
		if free == 0 && hint.is_some() {
			routes.capacity(0, hint);
			continue;
		}
		passes
			.run(async {
				let focus = hint.map(|h| (h.workspace_id.into(), h.task_id.into()));
				let taking = acquiring.counts().clone();
				let page = recovery
					.work_candidates(
						outside,
						if focus.is_some() {
							Cursor::default()
						} else {
							cursor
						},
						focus,
					)
					.await?;
				if focus.is_none() {
					cursor = page.next;
				}
				let free = runtime.openings()?;
				let Assignment { jobs, relay } = fair.assign(&page.candidates, &taking, free);
				routes.capacity(free - jobs.len(), relay);
				for job in jobs {
					let permit = runtime
						.slots
						.clone()
						.try_acquire_owned()
						.map_err(|_| Error::Unavailable("Worker draining".into()))?;
					let (worker, routes) = (worker.clone(), routes.clone());
					let turn = acquiring.begin(job.task_id.into());
					let admission = runtime.store.admission.clone();
					let stopping = drain.clone();
					let slot = spawn_isolated_root(outside, move |child| {
						Box::pin(async move {
							let _busy = permit;
							// Wait before claiming a generation, without holding any database locks.
							let mut step = admission.admit().await;
							if *stopping.borrow() {
								return Ok(false);
							}
							step.assign_workspace(job.workspace_id);

							execute_slot(child, worker, routes, job.workspace_id.into(), turn).await
						})
					});
					slots.push(slot.join());
				}
				if focus.is_none() && maintenance.is_empty() {
					let now_inst = tokio::time::Instant::now();
					let sample = refresh <= now_inst;
					if sample {
						refresh = now_inst + Duration::from_secs(30);
					}
					let sweep_packages = next_package_sweep <= now_inst;
					if sweep_packages {
						next_package_sweep = now_inst + Duration::from_secs(3600);
					}
					let store = recovery.clone();
					maintenance.push(
						spawn_isolated_root(outside, move |child| {
							Box::pin(async move {
								maintain(&store, child, page.candidates, sample, sweep_packages)
									.await
							})
						})
						.join(),
					);
				}
				Ok(())
			})
			.await;
		outside.settle().await?;
		outside.require_disposed("Worker discovery")?;
	}
	routes.capacity(0, None);
	slots.collect::<Vec<_>>().await;
	maintenance.collect::<Vec<_>>().await;
	Ok(())
}

/// Look after one Task: warn of stalls, reclaim what stays stalled, and give up on model calls whose
/// Run is gone. Mostly nothing has come due, so this looks first and locks only for a change.
async fn keep_up(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	task: TaskId,
) -> Result<()> {
	let is_due = store
		.read_task(outside, ws, task, |state, now| state.upkeep_is_due(now))
		.await?;
	if !is_due {
		return Ok(());
	}
	// Decided again under the locks, since somebody else may have been quicker.
	store
		.transact_task(outside, ws, task, |state, now| state.keep_up(now))
		.await
}

async fn look_after(store: &Store, outside: &mut OutsideTx, row: Candidate) -> Result<()> {
	let ws = row.workspace;
	let CandidateTarget::Task(task) = row.target else {
		return crate::resources::advance(store, outside, ws).await;
	};
	if row.units.undelivered_outcomes > 0 {
		terminal::deliver(outside, store, store, store, ws, task).await?;
	}
	if row.units.expired_leases > 0 || row.units.active_runs > 0 {
		keep_up(store, outside, ws, task).await?;
	}
	Ok(())
}

async fn maintain(
	store: &Store,
	outside: &mut OutsideTx,
	candidates: Vec<Candidate>,
	sample: bool,
	sweep_packages: bool,
) -> Result<()> {
	let mut resources = BTreeSet::new();
	let mut result = Ok(());
	for row in candidates {
		let is_resource = !matches!(row.target, CandidateTarget::Task(_));
		if is_resource && !resources.insert(row.workspace) {
			continue;
		}
		// One that fails holds nobody else up, and the first error is reported.
		result = result.and(look_after(store, outside, row).await);
		outside.settle().await?;
	}
	if sample {
		for ws in store.with_expired_texts(outside).await? {
			store.forget_expired_texts(outside, ws).await?;
		}
		if telemetry::should_sample_metrics() {
			telemetry::runs::record_census(&store.census(outside).await?);
		}
	}
	if sweep_packages {
		let limits = crate::egress::packages::cache_policy()?;
		if let Err(error) = crate::egress::packages::sweep_idle_cache(store, outside, limits).await
		{
			tracing::warn!(%error, "Hourly idle package cache sweep failed");
		}
	}
	result
}

#[async_trait]
impl Maintenance for Store {
	async fn due(&self, outside: &mut OutsideTx) -> Result<Vec<WorkspaceId>> {
		let store = self.for_recovery();
		let mut due = store.actionable(outside).await?;
		due.extend(store.with_expired_texts(outside).await?);
		Ok(due)
	}

	async fn maintain(&self, outside: &mut OutsideTx, ws: WorkspaceId) -> Result<()> {
		let store = self.for_recovery();
		let pending = upkeep::keep_up(outside, &store, ws).await?;
		for id in pending {
			terminal::deliver(outside, &store, &store, &store, ws, id).await?;
		}
		store.forget_expired_texts(outside, ws).await?;
		crate::resources::advance(&store, outside, ws).await
	}
}

#[async_trait]
impl terminal::OutcomeSink for Store {
	async fn deliver(&self, outside: &mut OutsideTx, outcome: Outcome) -> Result<()> {
		let id = outcome.task.id;
		self.transact_task(outside, outcome.task.workspace_id, id, move |state, now| {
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
				let task_seq = task.last_task_seq() + 1;
				task.messages.push(Message {
					id: message_id,
					workspace_id: outcome.task.workspace_id,
					task_id: id,
					author: Author::System,
					recipient_run_ids: Vec::new(),
					priority: Default::default(),
					reason: None,
					task_seq,
					goal_revision: None,
					reply_to_id: None,
					board_kind: None,
					body,
					artifact_refs,
					claim_id: None,
					mcp_client: None,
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
	use aidash_application::{ports::WorkspaceRepository, provider_access::KeylessAccess};
	use aidash_domain::{
		RunPhase,
		ids::{ConnectionId, IdentityId, WorkspaceId},
		task::{GoalText, NewTask, TaskLimits},
	};

	#[test]
	fn a_busy_tenant_rotates_workspaces_and_tasks_and_yields_to_others() {
		use aidash_domain::scaling::ActionableUnits;
		let now = chrono::Utc::now();
		let row = |tenant, workspace, task, age, ready_runs| Candidate {
			tenant: Uuid::from_u128(tenant).into(),
			workspace: Uuid::from_u128(workspace).into(),
			target: CandidateTarget::Task(Uuid::from_u128(task).into()),
			oldest_wait: now - chrono::Duration::seconds(age),
			units: ActionableUnits {
				ready_runs,
				..ActionableUnits::NONE
			},
		};
		let rows = [
			row(1, 10, 100, 20, 2),
			row(1, 10, 101, 90, 2),
			row(1, 11, 102, 60, 2),
			row(2, 20, 103, 1, 2),
		];
		let mut fair = FairShare::default();
		let idle = BTreeMap::new();
		let full = fair.assign(&rows, &idle, 4);
		let order =
			|jobs: &[WorkReadySignal]| jobs.iter().map(|j| j.task_id.as_u128()).collect::<Vec<_>>();
		assert_eq!(order(&full.jobs), [101, 103, 102, 103]);
		let next = full.relay.unwrap();
		assert_eq!(next.tenant_id.as_u128(), 1);
		let spare = fair.assign(&rows[..3], &idle, 7);
		assert_eq!(order(&spare.jobs), [100, 102, 101, 102, 100, 101]);
		assert_eq!(spare.relay, None);
		let last = fair.assign(&rows[3..], &idle, 2);
		assert_eq!(last.relay.as_ref(), last.jobs.last());
	}

	/// Regressions (#2099): idle Slots locked the Tenant twice a second because Runs were at work,
	/// and while a Slot waited for that lock every scan sent another one after the same Run.
	#[test]
	fn a_slot_is_sent_only_for_a_run_that_nobody_has_or_is_about_to_take() {
		use aidash_domain::scaling::{ActionableUnits, RunDemand};
		let task = TaskId::from(Uuid::new_v4());
		let now = chrono::Utc::now();
		let sent = |acquiring: &Acquiring, units: ActionableUnits| {
			let row = Candidate {
				tenant: Uuid::new_v4().into(),
				workspace: Uuid::new_v4().into(),
				target: CandidateTarget::Task(task),
				oldest_wait: now,
				units,
			};
			let taking = acquiring.counts().clone();
			let assigned = FairShare::default().assign(&[row], &taking, 64);
			assigned.jobs.len()
		};
		let mut units = ActionableUnits {
			active_runs: 20,
			..ActionableUnits::NONE
		};
		units.add_leftover();
		let acquiring = Acquiring::default();
		assert_eq!(sent(&acquiring, units), 0, "nobody may lock the Tenant");
		units.add(RunDemand::Ready);
		units.add(RunDemand::ExpiredLease);
		assert_eq!(sent(&acquiring, units), 2);

		let first = acquiring.begin(task);
		assert_eq!(sent(&acquiring, units), 1);
		let second = acquiring.begin(task);
		assert_eq!(sent(&acquiring, units), 0);
		drop((first, second));
		assert_eq!(sent(&acquiring, units), 2);
		assert!(acquiring.counts().is_empty());
	}

	#[tokio::test]
	async fn only_the_target_generation_is_interrupted_and_reconnect_rechecks_news() {
		use aidash_domain::{ExecutionGeneration, ids::GoalRevision};
		use aidash_integrations::nats::{EnforcementSignal, NoticePriority, RunNewsSignal};
		let (_db, store, ws, _) = crate::testing::workspace().await;
		let auth = RunAuthority {
			workspace_id: ws,
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::FIRST.next().unwrap(),
		};
		let routes = Routes::default();
		let (news, rx) = watch::channel(0);
		let (interrupt, stop) = watch::channel(None);
		routes.change(|runs| {
			runs.insert(
				auth.run_id.get(),
				Active {
					auth,
					news,
					interrupt,
				},
			);
		});
		let hint = RunNewsSignal {
			workspace_id: ws.get(),
			task_id: auth.task_id.get(),
			run_id: auth.run_id.get(),
			goal_revision: GoalRevision::FIRST,
			priority: NoticePriority::Urgent,
			notice_id: Uuid::new_v4(),
		};
		routes.route(
			&store,
			WakeEvent::RunNews(RunNewsSignal {
				task_id: Uuid::new_v4(),
				..hint
			}),
		);
		assert_eq!(*rx.borrow(), 0);
		routes.route(&store, WakeEvent::RunNews(hint));
		assert_eq!(*rx.borrow(), 1);
		routes.route(&store, WakeEvent::RecheckPostgres);
		assert_eq!(*rx.borrow(), 2);
		let event = |execution_generation| {
			WakeEvent::Enforcement(EnforcementSignal {
				workspace_id: ws.get(),
				task_id: auth.task_id.get(),
				run_id: auth.run_id.get(),
				execution_generation,
				cause: Interrupt::AccessLost,
			})
		};
		routes.route(&store, event(ExecutionGeneration::FIRST));
		assert_eq!(*stop.borrow(), None);
		routes.route(&store, event(auth.generation));
		assert_eq!(*stop.borrow(), Some(Interrupt::AccessLost));
	}

	#[test]
	fn configured_slots_respect_the_process_limit() {
		let requested = NonZeroU16::new(8).unwrap();
		assert!(permitted_slots(requested, 0).is_err());
		assert_eq!(permitted_slots(requested, 3).unwrap().get(), 3);
		assert_eq!(permitted_slots(requested, u64::MAX).unwrap(), requested);
		// 20 Work connections leave six for non-step work and two per active step.
		let admission = database::admission::StepAdmission::new(20, 1);
		assert_eq!(
			worker_slots(NonZeroU16::new(64).unwrap(), &admission)
				.unwrap()
				.get(),
			7
		);
		assert_eq!(
			worker_slots(NonZeroU16::MIN, &admission).unwrap(),
			NonZeroU16::MIN
		);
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
	async fn a_worker_recovers_a_missed_signal_delivers_once_and_drains() {
		let (database, store, ws, person) = crate::testing::workspace().await;
		// Neither claiming and renewing a lease nor a maintenance pass may queue behind Work.
		let pools = database::runtime::ProcessPools {
			work: database.pool().await,
			control: database.pool().await,
			recovery: database.pool().await,
		};
		let isolated = Store::from_pools(pools, store.blobs.clone()).unwrap();
		isolated.pool.close().await;
		let auth = test_root(async |outside| {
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
			let run = WorkspaceRepository::read_task(&store, outside, ws, id, |state, _| {
				assert_eq!(state.tasks.len(), 1);
				Ok(*state.task(id)?.runs.keys().next().unwrap())
			})
			.await
			.unwrap();
			let (auth, _) = single(&isolated, watch::channel(false).1)
				.unwrap()
				.acquire_task_next(outside, ws, id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(auth.run_id, run);
			let first = store.earliest_deadline(outside).await.unwrap().unwrap();
			WorkspaceRepository::heartbeat_run(
				&isolated,
				outside,
				auth,
				chrono::Duration::minutes(1),
			)
			.await
			.unwrap();
			assert!(store.earliest_deadline(outside).await.unwrap().unwrap() > first);
			let demand = store.worker_demand(outside).await.unwrap();
			assert_eq!((demand.ready_runs, demand.active_runs), (0, 1));
			auth
		})
		.await;
		let id = auth.task_id;
		let worker = workers(isolated.clone(), NonZeroU16::MIN, None, None).unwrap();
		let drained = worker.run(async {
			tokio::time::sleep(Duration::from_millis(200)).await;
			test_root(async |outside| {
				// A person's stop decision also commits while Work is unavailable.
				let actor = crate::http::Actor {
					person,
					subject: "requester".into(),
					email: None,
					run: None,
					script: None,
				};
				let request = crate::http::Request {
					method: "POST".into(),
					path: format!("/api/workspaces/{ws}/tasks/{id}/stop"),
					headers: Default::default(),
					query: Default::default(),
					body: Default::default(),
				};
				let reply = crate::tasks::handle(
					&isolated,
					outside,
					&actor,
					ws,
					&["tasks", &id.to_string(), "stop"],
					&request,
				)
				.await
				.unwrap();
				assert!(reply.status.is_success());
			})
			.await;
			let started = tokio::time::Instant::now();
			loop {
				let delivered = test_root(async |outside| {
					store
						.read_task(outside, ws, id, |state, _| {
							Ok(state.task(id)?.delivered_at.is_some())
						})
						.await
						.unwrap()
				})
				.await;
				if delivered {
					let elapsed = started.elapsed();
					eprintln!("missed_signal_to_delivery_ms={}", elapsed.as_millis());
					assert!(elapsed <= Duration::from_secs(5));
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
			slots: Arc::new(Semaphore::new(1)),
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
						base_image: None,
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
			let (_news, updates) = watch::channel(0);
			let (auth, phase) = worker
				.execute_task_next_with_news(outside, ws, task, rx, updates)
				.await
				.unwrap()
				.unwrap();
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
		assert!(names.contains(&"peer_wait") && names.contains(&"participant_list"));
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
			slots: Arc::new(Semaphore::new(1)),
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
