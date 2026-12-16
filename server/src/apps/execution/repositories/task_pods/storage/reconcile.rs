//! Reconcile mounted filesystems independently of Pod lease renewal.
use super::*;
use crate::database::sweep;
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

	fn request(&self, target: u64) -> serde_json::Value {
		json!({"pod_id":self.pod_id,"generation":self.generation,"layer_id":self.layer_id,
            "claim_uid":self.claim_uid,"pool_id":self.pool_id,"target_bytes":target})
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
			self.clear_since = None;
		}
		if let Some(&(prev, _)) = self.readings.back() {
			if r.observed_at <= prev {
				return None;
			}
			if r.observed_at - prev > 30 {
				self.readings.clear();
				self.clear_since = None;
			}
		}
		let sample = r.sample(self);
		self.readings.push_back((r.observed_at, sample.used));
		self.readings.retain(|(at, _)| r.observed_at - *at <= 45);
		self.peak = self.peak.max(sample.used);
		if sample.urgent() {
			self.held = true;
			self.hold_since.get_or_insert(r.observed_at);
		}
		if self.held && sample.recovered() {
			let prior = *self.clear_since.get_or_insert(r.observed_at);
			if r.observed_at - prior >= 10 {
				self.held = false;
				self.hold_since = None;
				self.clear_since = None;
			}
		} else {
			self.clear_since = None;
		}
		Some(sample)
	}

	fn notice(&mut self, layer: &mut TaskLayer, notice: Option<String>) -> Result<()> {
		if self.notice == notice {
			return Ok(());
		}
		if let Some(text) = &notice {
			tracing::warn!(layer=%layer.id,task=%layer.task_id,%text,"Task Layer storage");
			let mut notices: Vec<String> = layer
				.stint_notices
				.as_ref()
				.map(|v| serde_json::from_value(v.0.clone()))
				.transpose()?
				.unwrap_or_default();
			notices.retain(|v| !v.starts_with("Task Layer storage: "));
			notices.push(format!("Task Layer storage: {text}"));
			layer.stint_notices = Some(Json(serde_json::to_value(notices)?));
		} else if let Some(notices) = layer
			.stint_notices
			.as_mut()
			.and_then(|v| v.0.as_array_mut())
		{
			notices.retain(|v| {
				!v.as_str()
					.is_some_and(|s| s.starts_with("Task Layer storage: "))
			});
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
	poll(store, &runner, &runtime.config.scratch_policy).await
}

pub(in crate::apps::execution::repositories::task_pods) async fn poll(
	store: &Store,
	runner: &impl RunnerTransport,
	config: &crate::config::ScratchOperatorPolicy,
) -> Result<()> {
	let _pass = sweep::Pass::start("storage_pressure");
	let reply = runner.request("GET", "/v2/storage-capacity", None).await;
	let response = reply.as_ref().ok().cloned().unwrap_or_default();
	cluster::observe(store, &response);
	let now = Utc::now().timestamp();
	let profile = cluster::profile(store).unwrap_or_default();
	let mut tx = store.pool.begin(&scope()).await?;
	let pods = TaskPod::objects()
		.filter(TaskPod::field_task_id().is_not_null())
		.filter(TaskPod::field_lease_expires_at().is_not_null())
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let ids = pods.iter().filter_map(|p| p.layer_id).collect::<Vec<_>>();
	if ids.is_empty() {
		tx.commit().await?;
		return Ok(());
	}
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_id().is_in(ids))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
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
	let mut reclaimed = HashSet::new();
	for (_, pod, reading) in work {
		if let Err(error) = sweep::attempt(
			"storage_pressure",
			pod.id,
			reconcile(
				store,
				runner,
				&pod,
				reading.as_ref(),
				profile,
				now,
				&mut reclaimed,
				config,
			),
		)
		.await && !sweep::busy(&error)
		{
			tracing::warn!(%error,pod=%pod.id,"Task Layer storage deferred");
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
	let ledger = format!("storage-pool:{pool}");
	if sweep::active() {
		require_space_nowait(tx, &ledger, Uuid::nil()).await?;
	} else {
		// lock-wait: operator expansion serializes pool reservations until commit.
		lock_space(tx, &ledger, Uuid::nil()).await?;
	}
	let reservations = TaskLayer::objects()
		.filter(TaskLayer::field_storage_pool().eq(Some(pool.to_owned())))
		.filter(TaskLayer::field_pending_bytes().is_not_null())
		.filter(TaskLayer::field_released_at().is_null())
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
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
	let (mut owner, mut h) = history(tx, layer.scratch_space_id, key, PlacementMode::Maintenance)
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

#[allow(clippy::too_many_arguments)]
async fn reconcile(
	store: &Store,
	runner: &impl RunnerTransport,
	found: &TaskPod,
	reading: Option<&Reading>,
	profile: Profile,
	now: i64,
	reclaimed: &mut HashSet<Uuid>,
	config: &crate::config::ScratchOperatorPolicy,
) -> Result<()> {
	let tenant = &found.tenant;
	let space = found.scratch_space_id;
	let Some(task) = found.task_id else {
		return Ok(());
	};
	let mut tx = store.pool.begin(&scope()).await?;
	let Some(object) =
		crate::apps::workspaces::repositories::scratch::hold_for_use(&mut *tx, tenant, space)
			.await?
	else {
		return Ok(());
	};
	require_space_nowait(&mut *tx, tenant, space).await?;
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.nowait()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let Some(mut pod) = pods
		.iter()
		.find(|p| {
			p.id == found.id
				&& p.task_id == Some(task)
				&& p.generation == found.generation
				&& p.layer_id == found.layer_id
				&& p.lease_expires_at.is_some_and(|d| d > Utc::now())
		})
		.cloned()
	else {
		return Ok(());
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_tenant().eq(tenant.clone()))
		.filter(TaskLayer::field_released_at().is_null())
		.select_for_update()
		.nowait()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let mut state = State::read(&layer)?;
	if layer.storage_bytes != pod.storage_bytes {
		return Err(Error::Conflict("Task Layer allocation mismatch".into()));
	}
	let settings = effective(store, &mut *tx, tenant).await?;
	let ceiling = layer.storage_ceiling_bytes.unwrap_or(layer.storage_bytes) as u64;
	let policy = profile.policy(&settings, ceiling);
	let deadline = config.task_pods.capacity_wait().as_secs() as i64;
	let mut request = None;
	let mut reclaim = false;
	let mut notice = None;
	let mut used = None;
	if let Some(r) = reading {
		if r.requested_bytes > ceiling
			|| r.requested_bytes > pod.storage_bytes as u64
			|| (state.pending.is_some() && layer.storage_pool.as_deref() != Some(&r.pool_id))
		{
			return Ok(());
		}
		let Some(sample) = state.record(r) else {
			return Ok(());
		};
		layer.storage_pool = Some(r.pool_id.clone());
		state.mounted_capacity = sample.capacity;
		state.pool_free = r.free_bytes;
		state.unit = profile.unit_bytes;
		used = Some(sample.used);
		if state
			.pending
			.as_ref()
			.is_some_and(|pending| r.confirmed(pending))
		{
			state.pending = None;
			layer.pending_bytes = None;
		}
		let current = pod.storage_bytes as u64;
		state.short_since = state.short_since.filter(|_| sample.needs_growth());
		if state.pending.is_none() && sample.needs_growth() {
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
					pool_room(&mut *tx, &r.pool_id, r.free_bytes.unwrap_or_default()).await?;
				let image = &store
					.capabilities
					.0
					.runner
					.as_ref()
					.ok_or(Error::Forbidden)?
					.image;
				let limits = crate::apps::execution::services::execution_pod_command::pod_settings(
					&object, tenant, config, image,
				)?;
				let available = limits
					.capacity_bytes
					.saturating_sub(occupied(&pods, Utc::now()).storage_bytes);
				let free = room.min(available);
				let target = policy.grow(current, free, sample);
				if count < 2
					&& let Some(target) = target
				{
					state.pending = Some(Increase {
						since: now,
						last_attempt: 0,
						previous_capacity: sample.capacity,
						target,
					});
					layer.pending_bytes = Some((target - current) as i64);
					pod.storage_bytes = target as i64;
					layer.storage_bytes = pod.storage_bytes;
					TaskPod::objects()
						.save_with_executor(&mut *tx, &pod)
						.await
						.map_err(DbError::from)?;
					state.short_since = None;
				} else {
					state.short_since.get_or_insert(now);
					if target.is_none() {
						// The warm pool controller sees short_since and drains
						// unused volumes before any Task needs offloading.
						reclaim = pods.iter().all(|p| p.task_id.is_some());
						notice=Some("Waiting for storage in the Scratch Space or the volume's physical pool.".into());
					} else {
						notice = Some(
							"Waiting for an expansion slot in the volume's physical pool.".into(),
						);
					}
				}
			} else {
				state.short_since = None;
				notice=Some("Automatic growth suspended until storage pool capacity and online expansion are available.".into());
			}
		}
		if let Some(pending) = &mut state.pending {
			if r.requested_bytes < pending.target && now - pending.last_attempt >= 30 {
				request = Some(r.request(pending.target));
				pending.last_attempt = now;
			}
			if now - pending.since >= 120 {
				notice = Some(format!(
					"Still waiting for the mounted Task Layer to grow to {}. Its reservation is retained.",
					waits::gib(pending.target)
				));
			}
		}
	} else {
		if !settings.adaptive_storage && state.pending.is_none() && !state.held {
			return Ok(());
		}
		state.readings.clear();
		state.clear_since = None;
		state.short_since = None;
		notice=Some("Automatic growth suspended. No trustworthy mounted filesystem measurement for 30 seconds.".into());
	}
	let overdue = state
		.hold_since
		.into_iter()
		.chain(state.pending.as_ref().map(|p| p.since))
		.any(|since| now - since >= deadline);
	if overdue {
		tracing::error!(%space,%task,layer=%layer.id,"Task Layer expansion exceeded the capacity wait deadline. Administrator assistance required");
	}
	if state.held {
		let reason=notice.get_or_insert_with(||"Task Layer low on writable space. New writes are waiting. Reads, deletion and result collection remain available.".into());
		waits::record_storage(&mut tx, tenant, task, reason).await?;
	} else {
		waits::clear_storage(&mut tx, task).await?;
	}
	if let Some(policy) = policy {
		learn(
			&mut *tx,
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
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	if let Some(body) = request {
		let answer = runner
			.request("POST", "/v3/task-pods/expand", Some(&body))
			.await?;
		if answer["rejected"] == true
			&& let Some(r) = reading
		{
			release_failed(store, &pod, r, &answer).await?;
		}
	}
	if reclaim && reclaimed.insert(space) {
		wait_release::reclaim_storage(store, tenant, space, task).await?;
	}
	if overdue && state.held {
		wait_release::notify_unresolvable(
			store,
			tenant,
			space,
			task,
			&HashSet::from([task]),
			false,
		)
		.await?;
	}
	Ok(())
}

/// Accept only a definitive refusal for this exact still-pending request.
/// Lost replies, timeouts, and a CSI resize still in progress keep the charge.
async fn release_failed(
	store: &Store,
	found: &TaskPod,
	r: &Reading,
	answer: &serde_json::Value,
) -> Result<()> {
	let mut tx = store.pool.begin(&scope()).await?;
	require_space_nowait(&mut *tx, &found.tenant, found.scratch_space_id).await?;
	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(found.id))
		.filter(TaskPod::field_generation().eq(found.generation))
		.select_for_update()
		.nowait()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(r.layer_id))
		.filter(TaskLayer::field_released_at().is_null())
		.select_for_update()
		.nowait()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let mut state = State::read(&layer)?;
	let (Some(inc), Some(delta)) = (&state.pending, layer.pending_bytes) else {
		return Ok(());
	};
	let previous = layer.storage_bytes - delta;
	if pod.layer_id != Some(layer.id)
		|| pod.storage_bytes != layer.storage_bytes
		|| delta <= 0
		|| state.claim_uid != r.claim_uid
		|| answer["claim_uid"] != r.claim_uid
		|| answer["target_bytes"] != inc.target
		|| answer["requested_bytes"] != previous
		|| answer["provisioned_bytes"]
			.as_i64()
			.is_none_or(|v| v > previous)
	{
		return Ok(());
	}
	state.pending = None;
	layer.pending_bytes = None;
	layer.storage_bytes = previous;
	pod.storage_bytes = previous;
	state.notice(
		&mut layer,
		Some(
			"The storage provider refused expansion. Only the unallocated increase was released."
				.into(),
		),
	)?;
	state.save(&mut layer)?;
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	TaskPod::objects()
		.save_with_executor(&mut *tx, &pod)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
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
