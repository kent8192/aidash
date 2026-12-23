//! Isolated execution uses a transport that contains no host command capability.
use crate::Result;
use async_trait::async_trait;
use serde_json::Value;
#[async_trait]
pub trait RunnerTransport: Send + Sync {
	async fn request(
		&self,
		outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value>;
}

/// The migration cleanup endpoint still identifies a legacy volume by Space.
pub fn legacy_purge(space: uuid::Uuid) -> Value {
	serde_json::json!({"scratch_space_id": space})
}

/// Base envelope before dispatch adds optional permission, gateway and file fields.
pub fn external_job(operation: uuid::Uuid, input: &Value) -> Value {
	serde_json::json!({
		"operation_id": operation, "profile_id": input["profile_id"], "job": input["job"]
	})
}

// Task Layer lifecycle bodies the server outbox sends (#1731). The contract
// fixtures in `runner/fixtures/` record these builders' output (#1730).

/// `EnsurePod`: the Task Pod settings plus the incarnation the command names.
pub fn ensure_pod(
	settings: Value,
	pod_generation: std::num::NonZeroU64,
	task_generation: std::num::NonZeroU64,
	claim_uid: Option<&str>,
	restore: Option<&str>,
	fresh: bool,
) -> Result<Value> {
	let mut body = settings;
	let fields = body
		.as_object_mut()
		.ok_or_else(|| crate::Error::Invalid("invalid Task Pod settings".into()))?;
	fields.insert("pod_generation".into(), serde_json::json!(pod_generation));
	fields.insert("task_generation".into(), serde_json::json!(task_generation));
	fields.insert("claim_uid".into(), serde_json::json!(claim_uid));
	fields.insert("restore".into(), serde_json::json!(restore));
	fields.insert("fresh".into(), serde_json::json!(fresh));
	Ok(body)
}

/// `StopPod` and `DeletePod` name the Space and the generation to end.
pub fn pod_lifecycle(space: uuid::Uuid, pod_generation: std::num::NonZeroU64) -> Value {
	serde_json::json!({"scratch_space_id": space, "pod_generation": pod_generation})
}

/// `Snapshot`: the Runner names a non-final reader by UUID, so an on-demand
/// copy travels as a Stint and only the server tells them apart. The claim is
/// named so that a volume recreated under the same name is never saved as this
/// Layer.
pub fn layer_snapshot(
	checkpoint: &aidash_domain::scratch::lifecycle::CheckpointKey,
	claim_uid: Option<&str>,
	task_generation: std::num::NonZeroU64,
	base: impl serde::Serialize,
	inherited: impl serde::Serialize,
) -> Value {
	use aidash_domain::scratch::lifecycle::CheckpointKey;
	let checkpoint = match checkpoint {
		CheckpointKey::Copy(id) => serde_json::json!({"of": "stint", "id": id}),
		other => serde_json::json!(other),
	};
	serde_json::json!({
		"checkpoint": checkpoint,
		"claim_uid": claim_uid,
		"task_generation": task_generation,
		"versions": {"base": base, "inherited": inherited},
	})
}

/// A Stint reader streams the snapshot of the Stint it names. The claim is
/// named for the same reason as in [`layer_snapshot`].
pub fn stint_snapshot(stint: uuid::Uuid, claim_uid: Option<&str>) -> Value {
	serde_json::json!({"stint_id": stint, "claim_uid": claim_uid})
}

/// `DeleteVolume`: release the claim the server named, for its generation.
pub fn layer_release(
	space: uuid::Uuid,
	claim_uid: Option<&str>,
	task_generation: std::num::NonZeroU64,
) -> Value {
	serde_json::json!({
		"scratch_space_id": space, "claim_uid": claim_uid, "task_generation": task_generation
	})
}

/// `POST /v1/allocations/{id}/ack` (ADR 0237): the receipt identity to retire.
pub fn allocation_ack(receipt: &super::pod_usage::AllocationReceipt) -> Value {
	serde_json::json!(aidash_runner_protocol::control::AllocationAck {
		instance: receipt.runner_instance,
		digest: receipt.digest.clone(),
	})
}

/// Only an exact echo of the receipt identity confirms the acknowledgement.
pub fn allocation_acknowledged(
	receipt: &super::pod_usage::AllocationReceipt,
	reply: &Value,
) -> bool {
	*reply
		== serde_json::json!(aidash_runner_protocol::control::AllocationAcknowledgement {
			allocation_id: receipt.allocation_id,
			instance: receipt.runner_instance,
			digest: receipt.digest.clone(),
			acknowledged: true,
		})
}

/// `POST /v3/task-pods/expand`: grow the claim of a live Pod generation.
pub fn expand_volume(
	pod_id: uuid::Uuid,
	generation: impl serde::Serialize,
	layer_id: uuid::Uuid,
	claim_uid: &str,
	pool_id: &str,
	target_bytes: u64,
) -> Value {
	serde_json::json!({
		"pod_id": pod_id, "generation": generation, "layer_id": layer_id,
		"claim_uid": claim_uid, "pool_id": pool_id, "target_bytes": target_bytes,
	})
}

/// `POST /v3/task-pool/reconcile` with `warm`: hold a Warm Pod ready.
pub fn warm_pod(
	pod_id: uuid::Uuid,
	generation: impl serde::Serialize,
	space: uuid::Uuid,
	settings: &impl serde::Serialize,
) -> Value {
	serde_json::json!({
		"action": "warm", "pod_id": pod_id, "generation": generation,
		"scratch_space_id": space, "settings": settings,
	})
}

/// `POST /v3/task-pool/reconcile` with `retire`: end a Warm Pod generation.
pub fn retire_warm_pod(
	pod_id: uuid::Uuid,
	generation: impl serde::Serialize,
	space: uuid::Uuid,
) -> Value {
	serde_json::json!({
		"action": "retire", "pod_id": pod_id, "generation": generation, "scratch_space_id": space,
	})
}
