//! Deletes the files of a Thread from a Pod-owned ephemeral Task Layer volume,
//! at most once per ticket of the server. The receipt is stored as an
//! annotation on the CSI Generic Ephemeral PVC (`<pod-name>-scratch`) or, on
//! clusters using the bounded disk `emptyDir` fallback, on the owning Pod
//! object itself (ADR 0278).
use super::*;
use aidash_runner_protocol::task::{
	ClearStatus, ClearThread, Cleared, ThreadWipePrecondition, ThreadWipeProbe, ThreadWipeStatus,
	VolumePresence,
};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

const CLEARS: &str = "aidash.run/thread-clears";

fn annotation(thread: Uuid) -> String {
	format!("aidash.run/thread-wipe-{thread}")
}

fn meta_clears(meta: &ObjectMeta) -> Reply<u64> {
	let held = meta.annotations.as_ref();
	held.and_then(|annotations| annotations.get(CLEARS))
		.map_or(Ok(0), |count| count.parse().map_err(|_| unavailable()))
}

/// The Thread wipes the CSI ephemeral claim has had (#2188).
pub(crate) fn thread_clears(claim: &PersistentVolumeClaim) -> Reply<u64> {
	meta_clears(&claim.metadata)
}

/// The Thread wipes an `emptyDir` Pod's ephemeral volume has had (ADR 0278).
pub(crate) fn pod_thread_clears(pod: &Pod) -> Reply<u64> {
	meta_clears(&pod.metadata)
}

fn wipe_call(thread: Uuid, clears: u64) -> V {
	json!({"thread_id": thread, "clears": clears})
}

fn meta_receipt(meta: &ObjectMeta, thread: Uuid) -> Option<String> {
	let annotations = meta.annotations.as_ref()?;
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

/// The Kubernetes object holding Thread-wipe annotations for a Pod-owned
/// ephemeral Task Layer volume.
enum Target {
	Claim(Box<PersistentVolumeClaim>),
	Pod(Box<Pod>),
}

impl Target {
	fn uid(&self) -> Reply<String> {
		match self {
			Self::Claim(claim) => claim.metadata.uid.clone().ok_or_else(unavailable),
			Self::Pod(pod) => live::ephemeral_claim_uid(pod, None).ok_or_else(unavailable),
		}
	}

	fn clears(&self) -> Reply<u64> {
		match self {
			Self::Claim(claim) => thread_clears(claim),
			Self::Pod(pod) => pod_thread_clears(pod),
		}
	}

	fn receipt(&self, thread: Uuid) -> Option<String> {
		match self {
			Self::Claim(claim) => meta_receipt(&claim.metadata, thread),
			Self::Pod(pod) => meta_receipt(&pod.metadata, thread),
		}
	}
}

impl Controller {
	async fn wipe_target(&self, pod_name: &str, p: &V) -> Reply<Option<Target>> {
		let claim_name = live::claim_name(pod_name);
		let (pod, claim) =
			tokio::try_join!(self.kube.get(pod_name), self.kube.get_claim(&claim_name))
				.map_err(|_| unavailable())?;
		if let Some(claim) = claim.filter(|c| c.metadata.deletion_timestamp.is_none()) {
			live::check_claim(p, &claim)?;
			return Ok(Some(Target::Claim(Box::new(claim))));
		}
		if let Some(pod) = pod.filter(|pod| !live::ended(pod) && live::uses_empty_dir(pod)) {
			return Ok(Some(Target::Pod(Box::new(pod))));
		}
		Ok(None)
	}

	/// Whether the Pod's ephemeral volume is still the volume with this UID and
	/// this many Thread wipes.
	pub(crate) async fn same_volume(&self, pod_name: &str, uid: &str, clears: u64) -> Reply<bool> {
		let claim_name = live::claim_name(pod_name);
		let (pod, claim) =
			tokio::try_join!(self.kube.get(pod_name), self.kube.get_claim(&claim_name))
				.map_err(|_| unavailable())?;
		if let Some(claim) = claim {
			return Ok(
				claim.metadata.uid.as_deref() == Some(uid) && thread_clears(&claim)? == clears
			);
		}
		let Some(pod) = pod.filter(|pod| !live::ended(pod) && live::uses_empty_dir(pod)) else {
			return Ok(false);
		};
		Ok(
			live::ephemeral_claim_uid(&pod, None).as_deref() == Some(uid)
				&& pod_thread_clears(&pod)? == clears,
		)
	}

	async fn annotate_target(&self, target: &Target, key: &str, value: &str) -> Reply<Target> {
		match target {
			Target::Claim(claim) => {
				let meta = &claim.metadata;
				let name = meta.name.as_deref().ok_or_else(unavailable)?;
				let mut patch = json!({"metadata":{
					"uid": meta.uid,
					"resourceVersion": meta.resource_version.as_ref().ok_or_else(stale)?,
					"annotations": {},
				}});
				patch["metadata"]["annotations"][key] = json!(value);
				let updated = self.kube.patch_claim(name, patch).await.map_err(|error| {
					if changed(&error) {
						stale()
					} else {
						unavailable()
					}
				})?;
				Ok(Target::Claim(Box::new(updated)))
			}
			Target::Pod(pod) => {
				let meta = &pod.metadata;
				let name = meta.name.as_deref().ok_or_else(unavailable)?;
				let mut patch = json!({"metadata":{
					"uid": meta.uid,
					"resourceVersion": meta.resource_version.as_ref().ok_or_else(stale)?,
					"annotations": {},
				}});
				patch["metadata"]["annotations"][key] = json!(value);
				let updated = self.kube.patch(name, patch).await.map_err(|error| {
					if changed(&error) {
						stale()
					} else {
						unavailable()
					}
				})?;
				Ok(Target::Pod(Box::new(updated)))
			}
		}
	}

	async fn count_wipe(&self, target: &Target) -> Reply<Target> {
		let count = target.clears()? + 1;
		self.annotate_target(target, CLEARS, &count.to_string())
			.await
	}

	/// Whether the Pod-owned ephemeral volume carries the receipt of this ticket.
	pub(crate) async fn probe_thread(
		&self,
		task: Uuid,
		call: TaskRequest<ClearStatus>,
	) -> Reply<ThreadWipeProbe> {
		let p = accept(task, &call)?;
		let request = &call.request;
		check_ticket(&request.wipe_ticket)?;
		self.refuse_retired(&p)?;
		let pod_name = name(&p);
		let Some(target) = self.wipe_target(&pod_name, &p).await? else {
			return Ok(ThreadWipeProbe {
				status: ThreadWipeStatus {
					wiped: false,
					volume: VolumePresence::Absent,
				},
				precondition: None,
			});
		};
		let receipt = target.receipt(request.thread_id);
		Ok(ThreadWipeProbe {
			status: ThreadWipeStatus {
				wiped: receipt.as_ref() == Some(&request.wipe_ticket),
				volume: VolumePresence::Present,
			},
			precondition: request
				.include_precondition
				.then(|| {
					Ok(ThreadWipePrecondition {
						claim_uid: target.uid()?,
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
		let pod_name = name(&p);
		// Two tickets must not both find the receipt they expect.
		let lock = self.session_lock(format!("wipe:{pod_name}"))?;
		let _serial = lock.lock().await;
		let target = self.wipe_target(&pod_name, &p).await?;
		let Some(wipe) = request.wipe_ticket else {
			let Some(target) = target else {
				return Ok(Cleared { cleared: true });
			};
			let counted = self.count_wipe(&target).await?;
			let call = wipe_call(request.thread_id, counted.clears()?);
			return at.files("clear_thread", &call).await;
		};
		let target = target
			.filter(|target| target.uid().ok().as_deref() == Some(wipe.expected.claim_uid.as_str()))
			.ok_or_else(stale)?;
		let receipt = target.receipt(request.thread_id);
		if receipt.as_ref() == Some(&wipe.ticket) {
			return Ok(Cleared { cleared: true });
		}
		if receipt != wipe.expected.receipt {
			return Err(stale());
		}
		let counted = self.count_wipe(&target).await?;
		let mut call = wipe_call(request.thread_id, counted.clears()?);
		call["ticket"] = json!(wipe.ticket);
		// An older helper must refuse this action instead of repeating a clear.
		let cleared: Cleared = at.files("wipe_thread", &call).await?;
		if cleared.cleared {
			let receipt = annotation(request.thread_id);
			self.annotate_target(&counted, &receipt, &wipe.ticket)
				.await?;
		}
		Ok(cleared)
	}
}
