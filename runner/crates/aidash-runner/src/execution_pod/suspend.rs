//! End a Task generation without ending the Pod incarnation that holds its files.
use super::*;
use crate::{
	ExecutionPodErrorCode as Code, refusal,
	task_pods::{Bound, live},
};
use aidash_runner_protocol::task::{PodSuspended, SuspendOutcome};
use futures::{StreamExt, stream::FuturesUnordered};

const DISCARD: &str = "termination_unconfirmed";

pub(crate) fn discarded() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::PodDiscarded,
		"Execution Pod was discarded",
	)
}

fn suspended() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::PodSuspended,
		"Execution Pod is suspended",
	)
}

fn closed(state: &Value, placement: &Value) -> bool {
	state["suspended_generation"]
		.as_u64()
		.zip(placement["task_generation"].as_u64())
		.is_some_and(|(held, requested)| held >= requested)
}

fn read_optional(path: &std::path::Path) -> Reply<Option<Value>> {
	match read(path) {
		Ok(value) => Ok(Some(value)),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(_) => Err(unavailable()),
	}
}

fn outcome(outcome: SuspendOutcome, terminated: u32) -> PodSuspended {
	PodSuspended {
		outcome,
		terminated,
		reason: (outcome == SuspendOutcome::Discarded).then(|| DISCARD.into()),
	}
}

impl Bound {
	/// The caller holds the Pod lock through the last receipt. A pending fence
	/// survives a crash, but only a confirmed scan makes retries a no-op.
	pub(crate) async fn suspend(&self) -> Reply<PodSuspended> {
		let scope = &self.scope;
		let lock = scope.session_lock(format!("checkpoint:{}", self.pod))?;
		let _copy = lock.lock().await;
		let p = scope.placement.as_ref().ok_or_else(bad)?;
		let path = scope.space_file(&self.pod);
		let mut state = scope.space_record(p)?;
		let Some(pod) = scope.pod(&self.pod).await? else {
			// Only a successful GET can establish absence. A vanished sandbox
			// still needs its exact node proof and allocation reconciliation.
			if let Some(uid) = state["pod_uid"].as_str() {
				if state["stopped_at"].is_null() {
					let reason = state["stop_reason"].as_str().unwrap_or("pod_lost");
					scope
						.stop_pod(&json!({"placement":p,"pod_uid":uid,"reason":reason}))
						.await?;
				} else {
					scope
						.allocation_owner()
						.reconcile_absent_allocation(
							&self.pod,
							uid,
							state["guard_terminated"] == true,
						)
						.await?;
				}
			}
			let stopped_reason = read_optional(&scope.root.join("stopped.json"))?
				.and_then(|v| v["reason"].as_str().map(str::to_owned));
			let retired_reason = read_optional(&scope.root.join("retire.json"))?
				.filter(|v| state["pod_uid"].is_null() || v["uid"] == state["pod_uid"])
				.and_then(|v| v["reason"].as_str().map(str::to_owned));
			let persisted_reason = if state["out_of_memory"] == true {
				Some("pod_oom".to_owned())
			} else {
				state["stop_reason"]
					.as_str()
					.map(str::to_owned)
					.or(stopped_reason)
					.or(retired_reason)
			};
			if scope.was_discarded(p)? {
				return Ok(PodSuspended {
					outcome: SuspendOutcome::Discarded,
					terminated: 0,
					reason: Some(persisted_reason.unwrap_or_else(|| DISCARD.into())),
				});
			}
			return Ok(PodSuspended {
				outcome: SuspendOutcome::Absent,
				terminated: 0,
				reason: persisted_reason,
			});
		};
		let p = &live::suspendable(&pod, p)?;
		let uid = pod_uid(&pod)?;
		if !state["pod_uid"].is_null() && state["pod_uid"] != uid {
			return Err(fail("stale_generation"));
		}
		if live::ended(&pod) || state["unconfirmed_stop"] == true || scope.was_discarded(p)? {
			let reason = state["stop_reason"]
				.as_str()
				.or_else(|| crate::task_pods::terminal_reason(&pod))
				.unwrap_or(DISCARD);
			scope
				.stop_pod(&json!({"placement":p,"pod_uid":uid,"reason":reason}))
				.await?;
			return Ok(PodSuspended {
				outcome: SuspendOutcome::Discarded,
				terminated: 0,
				reason: Some(reason.into()),
			});
		}
		if state["pod_uid"].is_null() {
			return Err(unavailable());
		}
		if closed(&state, p) && state["suspend_pending"] != true {
			return Ok(outcome(SuspendOutcome::Suspended, 0));
		}
		{
			// Serialize the fence with any in-flight call trying to extend its lease.
			let _lease = scope.lease_lock(p)?.lock_owned().await;
			state["suspended_generation"] = p["task_generation"].clone();
			state["suspend_pending"] = json!(true);
			save(&path, &state).map_err(unwritten)?;
		}
		let slots = state["command_slots"].as_u64().unwrap_or(32);
		scope.allow_commands(&self.pod, uid, false, slots).await?;
		for mut record in scope.records()? {
			if record["pod_uid"] == uid && active(&record) {
				record["status"] = json!("interrupted");
				record["outcome"] = json!("unknown");
				record["stop_reason"] = json!("lease_ended");
				scope.finish(&mut record)?;
			}
		}
		// Session links point to dead interpreters. Keep the command receipts and
		// permanent stop fences, but let a later generation start fresh sessions.
		for dir in ["execution-v2-python", "browser-runs"] {
			let entries = match std::fs::read_dir(scope.root.join(dir)) {
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
				result => result.map_err(|_| unavailable())?,
			};
			for entry in entries {
				let file = entry.map_err(|_| unavailable())?.path();
				if file.extension().is_some_and(|ext| ext == "json") {
					crate::journal::remove(&file).map_err(unwritten)?;
				}
			}
		}
		let receipt = tokio::time::timeout(
			Duration::from_secs(15),
			scope.helper(&self.pod, &["terminate-all"]),
		)
		.await
		.ok()
		.and_then(Result::ok)
		.unwrap_or_default();
		let count = receipt["terminated"]
			.as_u64()
			.and_then(|count| u32::try_from(count).ok());
		let mut total_terminated = count;
		let mut both_confirmed = count.is_some() && receipt["confirmed"] == true;
		if both_confirmed && has_acp_auth_container(&pod) {
			match scope.terminate_acp_auth(&self.pod).await {
				Ok(auth_count) => {
					total_terminated =
						total_terminated.map(|exec_count| exec_count.saturating_add(auth_count));
				}
				Err(_) => {
					both_confirmed = false;
				}
			}
		}
		if both_confirmed && let Some(count) = total_terminated {
			// Stamp confirmed termination on records interrupted by this suspend BEFORE
			// clearing `suspend_pending` so `scripts/stop`, `preview_stop`, and
			// `background_ended` all share one immutable confirmation proof (H3-3, M3-2).
			for mut record in scope.records()? {
				if record["pod_uid"] == uid
					&& record["status"] == "interrupted"
					&& record["pod_stop_confirmed"] != true
				{
					record["pod_stop_confirmed"] = json!(true);
					scope.persist(&record)?;
				}
			}
			let mut state = scope.space_record(p)?;
			state["suspend_pending"] = json!(false);
			save(&path, &state).map_err(unwritten)?;
			return Ok(outcome(SuspendOutcome::Suspended, count));
		}
		let body = json!({"placement":p,"pod_uid":uid,"reason":DISCARD});
		// Persist the discard before deletion. monitor_one resumes an incomplete stop.
		let mut state = scope.space_record(p)?;
		scope.closing(&path, &mut state, &body)?;
		scope.stop_pod(&body).await?;
		Ok(outcome(
			SuspendOutcome::Discarded,
			total_terminated.unwrap_or(0),
		))
	}
}

impl Controller {
	pub(crate) fn was_discarded(&self, p: &Value) -> Reply<bool> {
		let path = self.task_journal(p)?.join("stopped.json");
		match read(&path) {
			Ok(record) => Ok(record["reason"] == DISCARD),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
				Ok(self.space_record(p)?["stop_reason"] == DISCARD)
			}
			Err(_) => Err(unavailable()),
		}
	}

	pub(crate) fn refuse_discarded(&self, p: &Value) -> Reply<()> {
		if self.was_discarded(p)? {
			return Err(discarded());
		}
		Ok(())
	}

	pub(crate) fn require_running(&self, p: &Value) -> Reply<()> {
		let state = self.space_record(p)?;
		if !state["task_generation"].is_null() && state["task_generation"] != p["task_generation"] {
			return Err(fail("stale_generation"));
		}
		if closed(&state, p) || state["rebind_pending"] == true {
			return Err(suspended());
		}
		Ok(())
	}

	/// A retry may find the new binding before its Kubernetes patch, or the
	/// patch before its journal update. Neither case should reinitialize /work.
	pub(super) async fn rebind_if_needed(
		&self,
		pod: &Pod,
		p: &Value,
		deadline: u64,
		state: &mut Value,
		runtime: &dyn SandboxRuntime,
		slots: u64,
	) -> Reply<()> {
		let name = pod.metadata.name.as_deref().ok_or_else(unavailable)?;
		let uid = pod.metadata.uid.as_deref().ok_or_else(unavailable)?;
		let generation = p["task_generation"].as_u64().ok_or_else(bad)?;
		let path = self.space_file(name);
		if live::rebindable(pod, p) {
			let old = live::placement(pod).ok_or_else(bad)?;
			match self.bound(&old)?.suspend().await?.outcome {
				SuspendOutcome::Suspended => (),
				SuspendOutcome::Discarded | SuspendOutcome::Absent => return Err(discarded()),
			}
			let current = self.pod(name).await?.ok_or_else(discarded)?;
			live_incarnation(&current, uid)?;
			live::effective(&current, &old)?;
			if deadline <= now() as u64 {
				return Err(fail("stale_generation"));
			}
			// Persist the intended rebind target BEFORE mutating the helper's
			// BINDING file so a crash before Kubernetes patch can still advance
			// from an interrupted intermediate generation to a newer one (H2-4).
			*state = self.space_record(p)?;
			let mut targets = state["rebind_targets"]
				.as_array()
				.cloned()
				.unwrap_or_default();
			let prior_candidates: Vec<Value> = targets
				.iter()
				.rev()
				.filter(|candidate| {
					*candidate != &old
						&& *candidate != p && candidate["task_generation"]
						.as_u64()
						.is_some_and(|held| held < generation)
				})
				.cloned()
				.collect();
			if !targets.iter().any(|candidate| candidate == p) {
				targets.push(p.clone());
			}
			state["rebind_targets"] = Value::Array(targets);
			state["rebind_pending"] = json!(true);
			save(&path, state).map_err(unwritten)?;

			let mut rebound = self
				.helper(name, &["rebind-task", &old.to_string(), &p.to_string()])
				.await
				.is_ok();
			if !rebound {
				for candidate in &prior_candidates {
					if self
						.helper(
							name,
							&["rebind-task", &candidate.to_string(), &p.to_string()],
						)
						.await
						.is_ok()
					{
						rebound = true;
						break;
					}
				}
			}
			if !rebound {
				// A lost reply is safe to replay only when fenced-exec proves
				// that the requested binding is already in place.
				self.helper(
					name,
					&[
						"fenced-exec",
						&p.to_string(),
						&deadline.to_string(),
						BASE,
						"ready",
					],
				)
				.await?;
			}
			self.publish_placement(p, &current).await?;
			*state = self.space_record(p)?;
			if let Some(fields) = state.as_object_mut() {
				fields.remove("rebind_targets");
			}
		} else {
			live::effective(pod, p)?;
			if closed(state, p) {
				return Err(suspended());
			}
			if state["rebind_pending"] != true && state["suspended_generation"].is_null() {
				return self.renew_lease(p, deadline).await;
			}
		}
		state["task_generation"] = json!(generation);
		state["suspended_generation"] = Value::Null;
		state["rebind_pending"] = json!(true);
		state["reused"] = json!(true);
		save(&path, state).map_err(unwritten)?;
		self.replace_lease(p, deadline).await?;
		self.require_current_helper(name, uid, state).await?;
		// Suspension closed admission. Keep it closed through the probes, even
		// when the Runner lost a previous rebind response.
		self.helper(name, &["ready"]).await?;
		let docker = state["docker_enabled"] == true;
		let mode = if docker { "docker" } else { "normal" };
		let report = self
			.helper(
				name,
				&["probe", mode, "/scratch-system/image-root/rootfs", "user"],
			)
			.await?;
		let limit = state["guard"]["guest_processes"]
			.as_u64()
			.ok_or_else(unavailable)?;
		verify_guest(runtime, &report, docker, limit)?;
		self.verify_packages(name, runtime, docker).await?;
		self.open_lease()?;
		self.allow_commands(name, uid, true, slots).await?;
		state["guard"]["user_evidence"] = report;
		state["admitted"] = json!(true);
		state["admitted_pod_uid"] = json!(uid);
		state["rebind_pending"] = json!(false);
		state["command_slots"] = json!(slots);
		save(&path, state).map_err(unwritten)
	}

	pub(crate) async fn revoke_expired(&self) {
		let mut ticks = tokio::time::interval(Duration::from_secs(5));
		ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		let mut checks = FuturesUnordered::new();
		loop {
			tokio::select! {
				_ = checks.next(), if !checks.is_empty() => continue,
				_ = ticks.tick() => {}
			}
			match self.placed_pods().await {
				Err(error) => tracing::warn!(%error, "Execution lease inventory unavailable"),
				Ok(pods) => {
					for placed in pods {
						if !placed.placement["task_generation"].is_null() {
							checks.push(self.revoke_if_expired(placed));
						}
					}
				}
			}
		}
	}

	async fn revoke_if_expired(&self, placed: crate::task_pods::Placed) {
		let p = &placed.placement;
		let check = async {
			// An ensure or another scan may still own this Pod. Retry it next
			// tick without queuing behind it or delaying another Pod's expiry.
			let Ok(_lock) = self.pod_lock(field(p, "pod_id")?)?.try_lock_owned() else {
				return Ok(());
			};
			let state = self.space_record(p)?;
			if state["pod_uid"] != placed.uid
				|| state["task_generation"] != p["task_generation"]
				|| state["unconfirmed_stop"] == true
				|| (closed(&state, p) && state["suspend_pending"] != true)
			{
				return Ok(());
			}
			let at = self.bound(p)?;
			if state["suspend_pending"] == true || at.scope.open_lease().is_err() {
				at.suspend().await?;
			}
			Ok::<_, Failure>(())
		}
		.await;
		if let Err(error) = check {
			tracing::warn!(%error,uid=%placed.uid,"Execution lease revocation failed");
		}
	}
}
