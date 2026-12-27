//! Reconcile mounted filesystems independently of Pod lease renewal. The
//! readings feed the storage machine (`Sample`, `GrowthWanted`,
//! `VolumeResized`); the outbox sends the growth request and turns a
//! definitive refusal into `GrowthRefused` (#1731).
use super::*;
use crate::database::sweep;
use aidash_domain::agent_result::PodNotice;
use aidash_domain::scratch::lifecycle::{Observation, ObservationKind, StorageState};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Deserialize)]
struct Reading {
	pod_id: Uuid,
	generation: i64,
	layer_id: Uuid,
	claim_uid: String,
	pool_id: String,
	free_bytes: Option<u64>,
	observed_at: i64,
	capacity_bytes: u64,
	used_bytes: u64,
	available_bytes: u64,
	requested_bytes: u64,
	provisioned_bytes: u64,
}

impl Reading {
	fn sample(&self, state: &State) -> Sample {
		let prior = state
			.readings
			.iter()
			.rev()
			.find(|(at, _)| (30..=45).contains(&(self.observed_at.saturating_sub(*at))));
		Sample {
			capacity: self.capacity_bytes,
			used: self.used_bytes,
			available: self.available_bytes,
			prior_used: prior.map(|(_, used)| *used),
			elapsed_secs: prior.map_or(0, |(at, _)| (self.observed_at - at) as u64),
		}
	}

	fn valid(&self, now: i64) -> bool {
		(0..=30).contains(&now.saturating_sub(self.observed_at))
			&& self.generation > 0
			&& !self.claim_uid.is_empty()
			&& !self.pool_id.is_empty()
			&& self.provisioned_bytes > 0
			&& self.requested_bytes > 0
			&& self.capacity_bytes <= self.provisioned_bytes
			&& self
				.used_bytes
				.checked_add(self.available_bytes)
				.is_some_and(|n| n <= self.capacity_bytes)
			&& self.sample(&State::default()).valid()
	}

	fn confirmed(&self, inc: &Increase) -> bool {
		self.requested_bytes >= inc.target
			&& self.provisioned_bytes >= inc.target
			&& self.capacity_bytes > inc.previous_capacity
	}
}

impl State {
	fn record(&mut self, r: &Reading) -> Option<Sample> {
		if self.generation == r.generation
			&& !self.claim_uid.is_empty()
			&& self.claim_uid != r.claim_uid
		{
			return None;
		}
		if self.generation != r.generation {
			if self.pending.is_some() && self.claim_uid != r.claim_uid {
				return None;
			}
			self.generation = r.generation;
			self.claim_uid = r.claim_uid.clone();
			self.readings.clear();
		}
		if let Some(&(prev, _)) = self.readings.back() {
			if r.observed_at <= prev {
				return None;
			}
			if r.observed_at - prev > 30 {
				self.readings.clear();
			}
		}
		let sample = r.sample(self);
		self.readings.push_back((r.observed_at, sample.used));
		self.readings.retain(|(at, _)| r.observed_at - *at <= 45);
		self.peak = self.peak.max(sample.used);
		Some(sample)
	}

	fn notice(&mut self, layer: &mut TaskLayer, notice: Option<String>) -> Result<()> {
		if self.notice == notice {
			return Ok(());
		}
		if let Some(text) = &notice {
			tracing::warn!(layer=%layer.id,task=%layer.task_id,%text,"Task Layer storage");
		}
		if self.notice.is_some() || notice.is_some() {
			let mut notices: Vec<PodNotice> = layer
				.stint_notices
				.as_ref()
				.map(|v| serde_json::from_value(v.0.clone()))
				.transpose()?
				.unwrap_or_default();
			notices.retain(|v| !matches!(v, PodNotice::Storage { .. }));
			notices.extend(notice.clone().map(|words| PodNotice::Storage { words }));
			layer.stint_notices = Some(Json(serde_json::to_value(notices)?));
		}
		self.notice = notice;
		Ok(())
	}
}

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

pub(crate) async fn tick(store: &Store) -> Result<()> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let runtime = store
		.in_process
		.get()
		.ok_or_else(|| Error::Conflict("No execution policy".into()))?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| poll(outside, store, &runner, &runtime.config.scratch_policy).await,
	))
	.await
}

pub(in crate::apps::execution::repositories::task_pods) async fn poll(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	runner: &impl RunnerTransport,
	config: &crate::config::ScratchOperatorPolicy,
) -> Result<()> {
	let _pass = sweep::Pass::start("storage_pressure");
	let started = std::time::Instant::now();
	let reply = runner
		.request(outside, "GET", "/v2/storage-capacity", None)
		.await;
	let response = reply.as_ref().ok().cloned().unwrap_or_default();
	// Layer samples have their own timestamps. Even if another capacity
	// request won the cache race, interpret these with their own profile.
	let profile = cluster::observe(store, started, &response)
		.map(|reading| reading.profile)
		.unwrap_or_else(|| serde_json::from_value(response.clone()).unwrap_or_default());
	let now = Utc::now().timestamp();
	let maintenance = scope();
	let (pods, layers) = store
		.pool
		.scoped_with(outside, &maintenance, async |tx| {
			let pods = TaskPod::objects()
				.filter(TaskPod::field_task_id().is_not_null())
				.filter(TaskPod::field_lease_expires_at().is_not_null())
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?;
			let ids = pods.iter().filter_map(|p| p.layer_id).collect::<Vec<_>>();
			if ids.is_empty() {
				return Ok((pods, Vec::new()));
			}
			let layers = TaskLayer::objects()
				.filter(TaskLayer::field_id().is_in(ids))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?;
			Ok((pods, layers))
		})
		.await?;
	if layers.is_empty() {
		return Ok(());
	}
	let mut states = HashMap::new();
	for layer in layers {
		states.insert(layer.id, State::read(&layer)?);
	}
	let mut inputs = HashMap::new();
	for value in response["layers"].as_array().into_iter().flatten() {
		if let Ok(r) = serde_json::from_value::<Reading>(value.clone())
			&& r.valid(now)
		{
			inputs.insert((r.pod_id, r.generation), r);
		}
	}
	let mut work = Vec::new();
	for pod in pods {
		let Some(id) = pod.layer_id else { continue };
		let Some(state) = states.get(&id) else {
			continue;
		};
		let reading = inputs
			.remove(&(pod.id, pod.generation))
			.filter(|r| r.layer_id == id);
		let priority = if let Some(r) = &reading {
			(
				r.sample(state).exhaustion_secs(),
				r.available_bytes,
				state.short_since.unwrap_or(now),
			)
		} else {
			if state.pending.is_none() && state.readings.is_empty() && !profile.adaptive {
				continue;
			}
			if state
				.readings
				.back()
				.is_some_and(|(last, _)| now - last <= 30)
				|| (state.readings.is_empty()
					&& pod.ready_since.is_none_or(|at| now - at.timestamp() <= 30))
			{
				continue;
			}
			(u64::MAX, u64::MAX, now)
		};
		work.push((priority, pod, reading));
	}
	work.sort_by_key(|(priority, pod, _)| (*priority, pod.id));
	let mut reclaimed = HashMap::new();
	for (_, pod, reading) in work {
		let result = sweep::attempt(
			"storage_pressure",
			pod.id,
			reconcile(
				outside,
				store,
				&pod,
				reading.as_ref(),
				profile,
				now,
				&mut reclaimed,
				config,
			),
		)
		.await;
		if let Err(error) = result {
			if !sweep::busy(&error) {
				tracing::warn!(%error,pod=%pod.id,"Task Layer storage deferred");
			}
			outside.continue_after(error)?;
		}
	}
	reply?;
	Ok(())
}

// The pool lock is taken after the Space lock, always in that order. A
// deployment transaction can see reservations in other Tenants on this PV pool.
async fn pool_room(
	tx: &mut dyn TransactionExecutor,
	pool: &str,
	free: u64,
) -> Result<(usize, u64)> {
	Locked::storage_pool(tx, pool).await?;
	let ledger = TaskLayer::objects()
		.filter(TaskLayer::field_storage_pool().eq(Some(pool.to_owned())))
		.filter(TaskLayer::field_pending_bytes().is_not_null())
		.filter(TaskLayer::field_has_volume().eq(true));
	// A reservation in another Space still spends this physical pool.
	// Retain the foreground operator's existing pool-lock contract.
	let reservations: Vec<TaskLayer> = if sweep::active() {
		crate::database::lock_order::queries::query_all_models(
			tx,
			crate::database::lock_order::LockResource::ExecutionTaskLayers,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
				.and_where(reinhardt::query::Expr::col("storage_pool").eq(pool.to_owned()))
				.and_where(reinhardt::query::Expr::col("pending_bytes").is_not_null())
				.and_where(reinhardt::query::Expr::col("has_volume").eq(true))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?
	} else {
		ledger.all_with_executor(tx).await.map_err(DbError::from)?
	};
	let room = reservations.iter().fold(free, |n, row| {
		n.saturating_sub(row.pending_bytes.unwrap_or(0) as u64)
	});
	Ok((reservations.len(), room))
}

async fn learn(
	tx: &mut dyn TransactionExecutor,
	layer: &mut TaskLayer,
	policy: Policy,
	now: i64,
	used: Option<u64>,
) -> Result<()> {
	let Some(key) = &layer.history_key else {
		return Ok(());
	};
	let (mut owner, mut h) = history(tx, layer.scratch_space_id, key)
		.await?
		.unwrap_or_else(|| (layer.clone(), History::default()));
	h.observe(
		policy,
		&layer.task_id.to_string(),
		now,
		used,
		layer.pending_bytes.is_some(),
	);
	let updated = Some(Json(serde_json::to_value(h)?));
	if owner.id == layer.id {
		layer.storage_history = updated;
	} else {
		owner.storage_history = updated;
		TaskLayer::objects()
			.save_with_executor(tx, &owner)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}

enum Relief {
	Pending,
	Exhausted,
}

#[allow(clippy::too_many_arguments)]
async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	found: &TaskPod,
	reading: Option<&Reading>,
	profile: Profile,
	now: i64,
	reclaimed: &mut HashMap<Uuid, Relief>,
	config: &crate::config::ScratchOperatorPolicy,
) -> Result<()> {
	let tenant = &found.tenant;
	let space = found.scratch_space_id;
	let (Some(task), Some(layer_id)) = (found.task_id, found.layer_id) else {
		return Ok(());
	};
	let maintenance = scope();
	let Some((woke, reclaim, overdue, held)) = store
		.pool
		.scoped_with(outside, &maintenance, async |tx| {
			// lifecycle::load reuses this slot after the settings read (ADR 0256).
			Locked::slot_in(&mut **tx, tenant, space).await?;
			let Some(object) = crate::apps::workspaces::repositories::scratch::hold_for_use(
				&mut **tx, tenant, space,
			)
			.await?
			else {
				return Ok(None);
			};
			let Some(mut rows) = lifecycle::load(tx, layer_id).await? else {
				return Ok(None);
			};
			let pods : Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
				.await
				?;
			let current = rows.pod.as_ref().is_some_and(|p| {
				p.id == found.id
					&& p.task_id == Some(task)
					&& p.generation == found.generation
					&& p.lease_expires_at.is_some_and(|d| d > Utc::now())
			});
			if !current
				|| rows.layer.task_id != task
				|| rows.layer.tenant != *tenant
				|| rows.layer.state != LayerState::Active.as_str()
			{
				return Ok(None);
			}
	let mut state = State::read(&rows.layer)?;
	let growing = rows.layer.storage_phase == StorageState::Growing.as_str();
	if !growing {
		// The storage machine withdrew or confirmed it.
		state.pending = None;
	}
	let pod_bytes = rows.pod.as_ref().map_or(0, |p| p.storage_bytes);
	if rows.layer.storage_bytes != pod_bytes {
		return Err(Error::Conflict("Task Layer allocation mismatch".into()));
	}
			let settings = effective(store, &mut **tx, tenant).await?;
			let ceiling = rows
				.layer
				.storage_ceiling_bytes
				.unwrap_or(rows.layer.storage_bytes) as u64;
			let policy = profile.policy(&settings, ceiling);
			let deadline = config.task_pods.capacity_wait().as_secs() as i64;
			let mut events = Vec::new();
			let mut reclaim = false;
			let mut notice = None;
			let mut used = None;
			if let Some(r) = reading {
				if r.requested_bytes > ceiling
					|| r.requested_bytes > pod_bytes as u64
					|| (growing && rows.layer.storage_pool.as_deref() != Some(&r.pool_id))
				{
					return Ok(None);
				}
				let Some(sample) = state.record(r) else {
					return Ok(None);
				};
		events.push(Event::Sample {
			urgent: sample.urgent(),
			recovered: sample.recovered(),
		});
		rows.layer.storage_pool = Some(r.pool_id.clone());
		state.mounted_capacity = sample.capacity;
		state.pool_free = r.free_bytes;
		state.unit = profile.unit_bytes;
		used = Some(sample.used);
		let mut growing = growing;
		if growing
			&& state
				.pending
				.as_ref()
				.is_some_and(|pending| r.confirmed(pending))
		{
			// The volume holds the target: what the Runner measured.
			events.push(Event::Observed(Observation {
				pod_id: Some(found.id),
				task_layer_id: Some(layer_id),
				pod_generation: u64::try_from(found.generation)
					.ok()
					.and_then(NonZeroU64::new),
				task_generation: u64::try_from(rows.layer.task_generation)
					.ok()
					.and_then(NonZeroU64::new),
				observed_at: DateTime::from_timestamp(r.observed_at, 0).unwrap_or_else(Utc::now),
				kind: ObservationKind::VolumeResized {
					bytes: r.provisioned_bytes,
				},
			}));
			state.pending = None;
			rows.layer.pending_bytes = None;
			growing = false;
		}
		let current = pod_bytes as u64;
		state.short_since = state.short_since.filter(|_| sample.needs_growth());
		if !growing && sample.needs_growth() {
			if current >= ceiling
				|| policy.is_some_and(|p| {
					ceiling - current < p.unit && ceiling / p.unit <= current / p.unit
				}) {
				notice = Some(format!(
					"The Task Layer is at its storage ceiling ({}). Delete unnecessary files or move outputs.",
					waits::gib(ceiling)
				));
				state.short_since = None;
			} else if let Some(policy) = policy
				&& r.free_bytes.is_some()
			{
				let (count, room) =
					pool_room(&mut **tx, &r.pool_id, r.free_bytes.unwrap_or_default()).await?;
				let image = &store
					.capabilities
					.0
					.runner
					.as_ref()
					.ok_or(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted))?
					.image;
				let limits = crate::apps::execution::services::execution_pod_command::pod_settings(
					&object, tenant, config, image,
				)?;
				let available = limits
					.capacity_bytes
					.saturating_sub(occupied(&pods).storage_bytes);
				let free = room.min(available);
				let target = policy.grow(current, free, sample);
				if count < 2
					&& let Some(target) = target
				{
					// The reservation is durable before the request crosses
					// the Runner boundary; the outbox sends it (ADR 0210).
					state.pending = Some(Increase {
						since: now,
						last_attempt: 0,
						previous_capacity: sample.capacity,
						target,
					});
					rows.layer.pending_bytes = Some((target - current) as i64);
					rows.layer.storage_bytes = target as i64;
					if let Some(pod) = rows.pod.as_mut() {
						pod.storage_bytes = target as i64;
					}
					events.push(Event::GrowthWanted { target, fits: true });
					state.short_since = None;
				} else {
					state.short_since.get_or_insert(now);
					if let Some(target) = target {
						events.push(Event::GrowthWanted {
							target,
							fits: false,
						});
						notice = Some(
							"Waiting for an expansion slot in the volume's physical pool.".into(),
						);
					} else {
						// The warm pool controller sees short_since and drains
						// unused volumes before any Task needs offloading.
						reclaim = pods.iter().all(|p| p.task_id.is_some());
						notice=Some("Waiting for storage in the Scratch Space or the volume's physical pool.".into());
					}
				}
			} else {
				state.short_since = None;
				notice=Some("Automatic growth suspended until storage pool capacity and online expansion are available.".into());
			}
		}
		if let Some(pending) = &state.pending
			&& now - pending.since >= 120
		{
			notice = Some(format!(
				"Still waiting for the mounted Task Layer to grow to {}. Its reservation is retained.",
				waits::gib(pending.target)
			));
		}
	} else {
		if !settings.adaptive_storage && !growing && !rows.layer.storage_held {
			return Ok(None);
		}
		state.readings.clear();
		state.short_since = None;
		notice=Some("Automatic growth suspended. No trustworthy mounted filesystem measurement for 30 seconds.".into());
	}
	let mut woke = false;
	for event in &events {
		let applied = lifecycle::apply_rows(tx, rows, event, Utc::now()).await?;
		woke |= !applied.step.commands.is_empty();
		rows = applied.rows;
	}
	let held = rows.layer.storage_held;
	if held {
		state.hold_since.get_or_insert(now);
	} else {
		state.hold_since = None;
	}
	let overdue = state
		.hold_since
		.into_iter()
		.chain(state.pending.as_ref().map(|p| p.since))
		.any(|since| now - since >= deadline);
	if overdue {
		tracing::error!(%space,%task,layer=%layer_id,"Task Layer expansion exceeded the capacity wait deadline. Administrator assistance required");
	}
	if held {
		let reason=notice.get_or_insert_with(||"Task Layer low on writable space. New writes are waiting. Reads, deletion and result collection remain available.".into());
		waits::record_storage(tx, tenant, task, reason).await?;
	} else {
		waits::clear_storage(tx, task).await?;
	}
	let mut layer = rows.layer;
	if let Some(policy) = policy {
		learn(
			&mut **tx,
			&mut layer,
			policy,
			reading.map_or(now, |r| r.observed_at),
			used,
		)
		.await?;
	}
	state.notice(&mut layer, notice)?;
	state.save(&mut layer)?;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	Ok(Some((woke, reclaim, overdue, held)))
	})
	.await? else {
		return Ok(());
	};
	if woke {
		outbox::wake();
	}
	if reclaim && let std::collections::hash_map::Entry::Vacant(entry) = reclaimed.entry(space) {
		// A stow is asynchronous. Neither a queued stow nor a refused
		// attempt proves a shortage to the next Task in this Space.
		let state = entry.insert(Relief::Pending);
		if !wait_release::reclaim_storage(outside, store, tenant, space, task).await? {
			*state = Relief::Exhausted;
		}
	}
	if overdue && held && !matches!(reclaimed.get(&space), Some(Relief::Pending)) {
		wait_release::notify_unresolvable(
			outside,
			store,
			tenant,
			space,
			task,
			&HashSet::new(),
			false,
		)
		.await?;
	}
	Ok(())
}

/// Operator requests compete for the same two pool slots. A smaller Layer
/// needs a live reading before it can grow. Fixed allocations start at the
/// ceiling and can never reach this path.
pub(in crate::apps::execution::repositories::task_pods) async fn reserve_operator(
	tx: &mut dyn TransactionExecutor,
	pod: &TaskPod,
	layer: &mut TaskLayer,
	target: u64,
) -> Result<()> {
	let mut state = State::read(layer)?;
	let now = Utc::now().timestamp();
	let Some(pool) = layer.storage_pool.as_deref() else {
		return Err(Error::Conflict(
			"Task Layer has no verified storage pool".into(),
		));
	};
	if state.generation != pod.generation
		|| state
			.readings
			.back()
			.is_none_or(|(at, _)| !(0..=30).contains(&(now - *at)))
		|| state.mounted_capacity == 0
		|| state.pool_free.is_none()
	{
		return Err(Error::Conflict(
			"Task Layer expansion requires a current filesystem and pool measurement".into(),
		));
	}
	if state.unit == 0 || !target.is_multiple_of(state.unit) {
		return Err(Error::Invalid(
			"Task Layer expansion must use whole provider allocation units".into(),
		));
	}
	let (count, room) = pool_room(tx, pool, state.pool_free.unwrap_or_default()).await?;
	let increment = target - pod.storage_bytes as u64;
	if count >= 2 || room < increment {
		return Err(Error::QueueLimit);
	}
	state.pending = Some(Increase {
		since: now,
		last_attempt: 0,
		previous_capacity: state.mounted_capacity,
		target,
	});
	layer.pending_bytes = Some(increment as i64);
	state.save(layer)
}
