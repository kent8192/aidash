//! Deletes the files of a Thread from a Task Layer, at most once per ticket of
//! the server. The receipt is an annotation of the claim: it moves with the
//! volume to a later Pod and is gone together with it (ADR 0217).
use super::*;
use aidash_runner_protocol::task::{
	ClearStatus, ClearThread, Cleared, ThreadWipePrecondition, ThreadWipeProbe, ThreadWipeStatus,
	VolumePresence,
};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;

fn annotation(thread: Uuid) -> String {
	format!("aidash.run/thread-wipe-{thread}")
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
		let thread = json!({"thread_id":request.thread_id});
		let Some(wipe) = request.wipe_ticket else {
			if claim.is_none() {
				return Ok(Cleared { cleared: true });
			}
			return at.files("clear_thread", &thread).await;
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
		let version = claim.metadata.resource_version.ok_or_else(stale)?;
		let cleared: Cleared = at.files("clear_thread", &thread).await?;
		if cleared.cleared {
			let mut patch = json!({"metadata":{
				"uid": wipe.expected.claim_uid,
				"resourceVersion": version,
				"annotations": {},
			}});
			patch["metadata"]["annotations"][annotation(request.thread_id)] = json!(wipe.ticket);
			self.kube.patch_claim(&name, patch).await.map_err(|error| {
				if changed(&error) {
					stale()
				} else {
					unavailable()
				}
			})?;
		}
		Ok(cleared)
	}
}
