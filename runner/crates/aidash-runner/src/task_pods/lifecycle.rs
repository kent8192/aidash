//! Starts and ends one Pod incarnation of a Task. The server decides when and
//! repeats a command until it is answered, so every step here can run again.
use super::*;
use aidash_runner_protocol::{
	PodReceipt,
	task::{
		EnsurePod, PodLifecycle, PodRenewed, PodSuspended, Quiesce, RenewPod, RetirePods,
		SuspendPod,
	},
};
use std::collections::BTreeSet;

impl Controller {
	/// Run the Pod of this incarnation on the volume the request allows.
	pub(crate) async fn start_task_pod(
		&self,
		task: Uuid,
		request: TaskRequest<EnsurePod>,
	) -> Reply<PodReceipt> {
		let p = accept(task, &request)?;
		let TaskRequest {
			placement,
			lease_expires_at,
			request: settings,
			..
		} = request;
		let runtime = self.runtime(settings.runtime)?;
		runtime.admit(&settings.accelerators)?;
		let named = &settings.incarnation;
		if named.as_ref().is_some_and(|named| {
			named.pod_generation != placement.fence.pod_generation
				|| named.task_generation != placement.fence.task_generation
		}) || settings.scratch_space_id != placement.scratch_space_id.to_string()
			|| settings.capacity_bytes != placement.capacity.storage_bytes
			|| settings
				.tenant_id
				.as_deref()
				.is_none_or(|tenant| tenant.trim().is_empty())
		{
			return Err(bad());
		}
		let volume = Volume::of(named.as_ref())?;
		let mut body = serde_json::to_value(&settings).map_err(|_| bad())?;

		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		let _layer = self.layer_lock(&p)?.lock_owned().await;
		still_granted(&p, lease_expires_at)?;
		body["placement"] = self.mountable(&p, &volume, &body).await?;
		self.execution_scope(&body)?
			.ensure_pod(
				&body,
				&volume,
				runtime.as_ref(),
				Some(lease_expires_at.unsigned_abs()),
			)
			.await
	}

	/// Check that this placement may run a Pod now, and put its generations on
	/// the Warm Pod it takes over. Returns the placement the Pod runs with.
	async fn mountable(&self, p: &V, volume: &Volume, body: &V) -> Reply<V> {
		// A newer placement takes precedence over evidence that this one ended.
		if self.retired_generation(id(&p["pod_id"])?)? == positive(&p["pod_generation"])?
			&& !self.newer_journal(p)?
		{
			return Err(crate::execution_pod::discarded());
		}
		self.refuse_other_writers(p).await?;
		if self.stop_recorded(p)? || self.was_discarded(p)? {
			return Err(crate::execution_pod::discarded());
		}
		let (pod, claim) = self.held(p).await?;
		// Check loss before volume admission: losing a Pod also removes its PVC.
		if pod.as_ref().is_some_and(live::ended)
			|| (pod.is_none() && !self.space_record(p)?["pod_uid"].is_null())
		{
			return Err(crate::execution_pod::discarded());
		}
		let warm = pod.as_ref().filter(|pod| live::claimable(pod, p));
		let effective = match &pod {
			Some(pod) if warm.is_none() && !live::rebindable(pod, p) => live::effective(pod, p)?,
			_ => p.clone(),
		};
		let empty_dir = pod.as_ref().is_some_and(live::uses_empty_dir)
			|| (pod.is_none()
				&& self
					.config
					.get("storage_class")
					.and_then(V::as_str)
					.is_none_or(str::is_empty));
		if empty_dir {
			volume.admit_ephemeral(pod.as_ref())?;
		} else {
			if pod.is_some() && claim.is_none() {
				return Err(live::layer_gone());
			}
			volume.admit(claim.as_ref())?;
			if let Some(claim) = &claim {
				live::check_claim(p, claim)?;
				live::check_storage(p, claim)?;
			}
		}
		if let Some(pod) = warm {
			let claim_name = live::claim_name(&name(p));
			let existing = pod
				.metadata
				.annotations
				.as_ref()
				.and_then(|notes| notes.get("aidash.run/settings"))
				.map(String::as_str);
			let warm_hash = crate::execution_pod::settings_hash(body, &claim_name, &V::Null)?;
			let claimed_hash =
				crate::execution_pod::settings_hash(body, &claim_name, &body["tenant_id"])?;
			if existing != Some(warm_hash.as_str()) && existing != Some(claimed_hash.as_str()) {
				return Err(crate::execution_pod::settings_mismatch());
			}
			let tenant =
				crate::execution_pod::validate_tenant(body["tenant_id"].as_str().ok_or_else(bad)?)?;
			let mut marked = body.clone();
			marked["placement"] = p.clone();
			let digest = crate::execution_pod::request_digest(&marked);
			self.claim_warm_pod(p, pod, &claimed_hash, tenant, &digest)
				.await?;
		}
		Ok(effective)
	}

	pub(crate) async fn suspend_task_pod(
		&self,
		task: Uuid,
		request: TaskRequest<SuspendPod>,
	) -> Reply<PodSuspended> {
		let p = accept(task, &request)?;
		if request.request.scratch_space_id != request.placement.scratch_space_id
			|| request.request.pod_generation != request.placement.fence.pod_generation
		{
			return Err(bad());
		}
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		still_granted(&p, request.lease_expires_at)?;
		self.refuse_retired(&p)?;
		self.bound(&p)?.suspend().await
	}

	pub(crate) async fn renew_task_pod(
		&self,
		task: Uuid,
		request: TaskRequest<RenewPod>,
	) -> Reply<PodRenewed> {
		let p = accept(task, &request)?;
		if request.request.scratch_space_id != request.placement.scratch_space_id
			|| request.request.pod_generation != request.placement.fence.pod_generation
		{
			return Err(bad());
		}
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		self.refuse_discarded(&p)?;
		self.refuse_retired(&p)?;
		let (pod, claim) = self.held(&p).await?;
		let pod = pod
			.filter(|pod| !live::ended(pod) && pod.metadata.deletion_timestamp.is_none())
			.ok_or_else(|| {
				refusal(
					StatusCode::CONFLICT,
					Code::PodUnavailable,
					"Execution Pod is unavailable",
				)
			})?;
		live::effective(&pod, &p)?;
		if let Some(claim) = claim {
			live::check_claim(&p, &claim)?;
			live::check_storage(&p, &claim)?;
		}
		let state = self.space_record(&p)?;
		self.require_running(&p)?;
		if state["pod_uid"] != json!(pod.metadata.uid) || state["unconfirmed_stop"] == true {
			return Err(stale());
		}
		let lease_expires_at = request.lease_expires_at;
		still_granted(&p, lease_expires_at)?;
		self.renew_lease(&p, lease_expires_at.unsigned_abs())
			.await?;
		Ok(PodRenewed { lease_expires_at })
	}

	/// End the Pod of one generation and leave its Task Layer volume alone.
	/// Whether there was a Pod to end.
	///
	/// The server retires an older generation with the current Task generation,
	/// but a late stop must not take down a newer binding.
	pub(crate) async fn end_task_pod(
		&self,
		task: Uuid,
		request: TaskRequest<PodLifecycle>,
	) -> Reply<bool> {
		let p = accept(task, &request)?;
		let (placement, named) = (&request.placement, &request.request);
		if named.scratch_space_id != placement.scratch_space_id
			|| named.pod_generation != placement.fence.pod_generation
			|| named.reason.trim().is_empty()
		{
			return Err(bad());
		}
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		self.end_pod(&p, named.reason.trim()).await
	}

	/// End the Pods of every generation up to the one named, and answer which had
	/// one. The work follows the Pods and journals that are left, not the number
	/// of generations.
	pub(crate) async fn retire_task_pods(
		&self,
		task: Uuid,
		request: TaskRequest<RetirePods>,
	) -> Reply<Vec<u64>> {
		let p = accept(task, &request)?;
		let (placement, named) = (&request.placement, &request.request);
		let through = named.through_generation;
		if named.scratch_space_id != placement.scratch_space_id
			|| !(1..=placement.fence.pod_generation).contains(&through)
			|| named.reason.trim().is_empty()
		{
			return Err(bad());
		}
		let older = |generation: u64| {
			let mut p = p.clone();
			p["pod_generation"] = json!(generation);
			p
		};
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		// The stop proof of the last one refuses a late start of any before it,
		// also of those that left nothing here.
		let mut generations = BTreeSet::from([through]);
		for generation in self.journaled_generations(&p)? {
			if !self
				.task_journal(&older(generation))?
				.join("stopped.json")
				.try_exists()
				.map_err(|_| unavailable())?
			{
				generations.insert(generation);
			}
		}
		for pod in self.every_pod_of(id(&p["pod_id"])?).await? {
			let generation = live::generation(&pod.metadata, live::POD_GENERATION);
			generations.insert(generation.ok_or_else(stale)?);
		}
		let (mut stopped, mut failure) = (Vec::new(), None);
		for &generation in generations.range(..=through).rev() {
			// One that does not end must not keep the others.
			match self.end_pod(&older(generation), named.reason.trim()).await {
				Ok(true) => stopped.push(generation),
				Ok(false) => {}
				Err(error) => {
					failure.get_or_insert(error);
				}
			}
		}
		failure.map_or(Ok(stopped), Err)
	}

	/// Runs under the Pod lock.
	async fn end_pod(&self, p: &V, reason: &str) -> Reply<bool> {
		let Some(pod) = self.kube.get(&name(p)).await.map_err(|_| unavailable())? else {
			// The guard still has to prove that a sandbox it knew has stopped.
			let body = json!({"placement":p,"reason":reason});
			self.execution_scope(&body)?.stop_pod(&body).await?;
			return Ok(false);
		};
		let recorded = live::placement(&pod)
			.filter(|held| {
				live::same_incarnation(held, p)
					&& held["task_generation"].as_u64() <= p["task_generation"].as_u64()
			})
			.ok_or_else(stale)?;
		let body = json!({"placement":recorded,"pod_uid":pod.metadata.uid,"reason":reason});
		self.execution_scope(&body)?.stop_pod(&body).await?;
		Ok(true)
	}

	/// Quiesce an idle live Pod so that its Task Layer holds still for a direct
	/// live checkpoint without deleting the Pod or its Pod-owned ephemeral
	/// volume (ADR 0278). Returns `false` while a command, a timed process or a
	/// viewer holds it.
	pub(crate) async fn quiesce_layer(
		&self,
		task: Uuid,
		request: TaskRequest<Quiesce>,
	) -> Reply<bool> {
		let p = accept(task, &request)?;
		self.refuse_retired(&p)?;
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		let (pod, claim) = self.held(&p).await?;
		if let Some(claim) = &claim {
			live::check_claim(&p, claim)?;
		}
		self.refuse_other_writers(&p).await?;
		let Some(pod) = pod.filter(|pod| !live::ended(pod)) else {
			return Ok(true);
		};
		let effective = live::effective(&pod, &p)?;
		let body = json!({"placement": effective});
		let scope = self.execution_scope(&body)?;
		if scope.is_held(&body)? {
			return Ok(false);
		}
		let pod_uid = pod.metadata.uid.as_deref().ok_or_else(unavailable)?;
		let slots = self.space_record(&p)?["command_slots"]
			.as_u64()
			.unwrap_or(32);
		self.allow_commands(&name(&p), pod_uid, false, slots)
			.await?;
		Ok(true)
	}
}
