//! Permanent v1 control endpoints and common Runner responses.
use super::ExecutionPodErrorCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationReceipt {
	pub protocol: String,
	pub allocation_id: Uuid,
	pub runner_instance: Uuid,
	pub tenant: String,
	pub area_id: Uuid,
	pub epoch: u64,
	pub operation_id: Uuid,
	pub started_at: String,
	pub ended_at: String,
	pub evidence: AllocationEvidence,
	pub digest: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationEvidence {
	pub pod_uid: Uuid,
	pub start_time: String,
	pub containers: Vec<ContainerStop>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerStop {
	pub name: String,
	pub finished_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RunnerHealth {
	pub protocol: String,
	pub runtime_class: String,
	pub image: String,
	pub maximum_seconds: u64,
	pub instance: Uuid,
	pub verified: bool,
	pub probe: Option<Probe>,
	pub python_verified: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Probe {
	pub resources: Resources,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Resources {
	pub cpu: f64,
	pub memory_bytes: u64,
	pub host_tasks: u64,
	pub working_bytes: u64,
	pub temporary_bytes: u64,
	pub swap_bytes: u64,
	pub processes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PodHealth {
	pub protocol: String,
	pub verified: bool,
	pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Activity {
	pub protocol: String,
	pub counts: BTreeMap<String, u64>,
	pub busy: bool,
	pub last_work_completed: serde_json::Number,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReceiptQuery {
	pub after: String,
	pub limit: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AllocationAck {
	pub instance: Uuid,
	pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AllocationAcknowledgement {
	pub allocation_id: Uuid,
	pub instance: Uuid,
	pub digest: String,
	pub acknowledged: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Refusal {
	pub code: ExecutionPodErrorCode,
	pub message: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub detail: Option<serde_json::Value>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptPage {
	pub instance: Uuid,
	pub receipts: Vec<AllocationReceipt>,
	pub next_after: String,
	pub pending_evidence: u64,
}
