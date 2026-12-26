//! Deletes the files of a Thread from a Task Layer, at most once per ticket of
//! the server. The receipt is an annotation of the claim: it moves with the
//! volume to a later Pod and is gone together with it (ADR 0217).
use super::*;
use aidash_runner_protocol::task::{
	ClearStatus, ClearThread, Cleared, ThreadWipePrecondition, ThreadWipeProbe, ThreadWipeStatus,
	VolumePresence,
};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;

const CLEARS: &str = "aidash.run/thread-clears";

fn annotation(thread: Uuid) -> String {
	format!("aidash.run/thread-wipe-{thread}")
}

/// The Thread wipes the volume has had. A wipe removes files and keeps the
/// claim and its patch receipts, so the count is the rest of what identifies
/// the volume (#2188). It is on the claim like the wipe receipt, so a Runner
/// with a new journal reads it too.
pub(crate) fn thread_clears(claim: &PersistentVolumeClaim) -> Reply<u64> {
	let held = claim.metadata.annotations.as_ref();
	held.and_then(|annotations| annotations.get(CLEARS))
		.map_or(Ok(0), |count| count.parse().map_err(|_| unavailable()))
}

/// What the helper is told: the Thread, and the count this wipe brought the volume to.
/// The helper keeps the count and refuses every patch claimed under a lower one.
fn wipe_call(thread: Uuid, counted: &PersistentVolumeClaim) -> Reply<V> {
	Ok(json!({"thread_id":thread,"clears":thread_clears(counted)?}))
}

/// The ticket of the last wipe of this Thread on the volume.
fn receipt(claim: &PersistentVolumeClaim, thread: Uuid) -> Option<String> {
	let annotations = claim.metadata.annotations.as_ref()?;
	annotations.get(&annotation(thread)).cloned()
}

fn check_ticket(ticket: &str) -> Reply<()> {
	if ticket.is_empty() || !ticket.bytes().all(|b| b.is_ascii_digit()) {
		return Err(bad());
	}
	Ok(())
}

/// The volume is no longer the one the server probed.
fn changed(error: &anyhow::Error) -> bool {
	matches!(
		error.downcast_ref::<kube::Error>(),
		Some(kube::Error::Api(status)) if matches!(status.code, 404 | 409)
	)
}

impl Controller {
	/// Whether the Layer's claim is still the volume with this UID and this many
	/// Thread wipes.
	pub(crate) async fn same_volume(&self, layer: Uuid, uid: &str, clears: u64) -> Reply<bool> {
		let name = live::claim_name(&layer.to_string());
		let claim = self.kube.get_claim(&name).await;
		let Some(claim) = claim.map_err(|_| unavailable())? else {
			return Ok(false);
		};
		Ok(claim.metadata.uid.as_deref() == Some(uid) && thread_clears(&claim)? == clears)
	}

	/// Annotate the claim as it was read. A change since then, or another claim
	/// under its name, refuses the patch.
	async fn annotate(
		&self,
		claim: &PersistentVolumeClaim,
		key: &str,
		value: &str,
	) -> Reply<PersistentVolumeClaim> {
		let meta = &claim.metadata;
		let name = meta.name.as_deref().ok_or_else(unavailable)?;
		let mut patch = json!({"metadata":{
			"uid": meta.uid,
			"resourceVersion": meta.resource_version.as_ref().ok_or_else(stale)?,
			"annotations": {},
		}});
		patch["metadata"]["annotations"][key] = json!(value);
		self.kube.patch_claim(name, patch).await.map_err(|error| {
			if changed(&error) {
				stale()
			} else {
				unavailable()
			}
		})
	}

	/// Count a wipe before it runs, so that one that stops midway counts too.
	async fn count_wipe(&self, claim: &PersistentVolumeClaim) -> Reply<PersistentVolumeClaim> {
		let count = thread_clears(claim)? + 1;
		self.annotate(claim, CLEARS, &count.to_string()).await
	}

	/// Whether the volume carries the receipt of this ticket.
	pub(crate) async fn probe_thread(
		&self,
		task: Uuid,
		call: TaskRequest<ClearStatus>,
	) -> Reply<ThreadWipeProbe> {
		let p = accept(task, &call)?;
		let request = &call.request;
		check_ticket(&request.wipe_ticket)?;
		self.refuse_retired(&p)?;
		let name = live::claim_name(id(&p["layer_id"])?);
		let claim = self
			.kube
			.get_claim(&name)
			.await
			.map_err(|_| unavailable())?;
		let Some(claim) = claim else {
			return Ok(ThreadWipeProbe {
				status: ThreadWipeStatus {
					wiped: false,
					volume: VolumePresence::Absent,
				},
				precondition: None,
			});
		};
		live::check_claim(&p, &claim)?;
		let receipt = receipt(&claim, request.thread_id);
		Ok(ThreadWipeProbe {
			status: ThreadWipeStatus {
				wiped: receipt.as_ref() == Some(&request.wipe_ticket),
				volume: VolumePresence::Present,
			},
			precondition: request
				.include_precondition
				.then(|| {
					Ok(ThreadWipePrecondition {
						claim_uid: claim.metadata.uid.ok_or_else(unavailable)?,
						receipt,
					})
				})
				.transpose()?,
		})
	}

	/// Delete the files of a Thread in its running Pod.
	pub(crate) async fn wipe_thread(
		&self,
		task: Uuid,
		call: TaskRequest<ClearThread>,
	) -> Reply<Cleared> {
		if let Some(wipe) = &call.request.wipe_ticket {
			check_ticket(&wipe.ticket)?;
		}
		let p = serde_json::to_value(&call.placement).map_err(|_| bad())?;
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let name = live::claim_name(id(&p["layer_id"])?);
		// Two tickets must not both find the receipt they expect.
		let lock = self.session_lock(format!("wipe:{name}"))?;
		let _serial = lock.lock().await;
		let claim = self
			.kube
			.get_claim(&name)
			.await
			.map_err(|_| unavailable())?;
		let Some(wipe) = request.wipe_ticket else {
			let Some(claim) = claim else {
				return Ok(Cleared { cleared: true });
			};
			let counted = self.count_wipe(&claim).await?;
			let call = wipe_call(request.thread_id, &counted)?;
			return at.files("clear_thread", &call).await;
		};
		let claim = claim
			.filter(|claim| claim.metadata.uid.as_ref() == Some(&wipe.expected.claim_uid))
			.ok_or_else(stale)?;
		live::check_claim(&p, &claim)?;
		let receipt = receipt(&claim, request.thread_id);
		if receipt.as_ref() == Some(&wipe.ticket) {
			return Ok(Cleared { cleared: true });
		}
		if receipt != wipe.expected.receipt {
			return Err(stale());
		}
		let counted = self.count_wipe(&claim).await?;
		let mut call = wipe_call(request.thread_id, &counted)?;
		call["ticket"] = json!(wipe.ticket);
		// An older helper must refuse this action instead of repeating a clear.
		let cleared: Cleared = at.files("wipe_thread", &call).await?;
		if cleared.cleared {
			let receipt = annotation(request.thread_id);
			self.annotate(&counted, &receipt, &wipe.ticket).await?;
		}
		Ok(cleared)
	}
}
