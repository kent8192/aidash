//! Core NATS carries hints only. PostgreSQL owns the contents, order and authority.
use crate::{Error, Result};
use aidash_domain::ids::{ExecutionGeneration, GoalRevision};
pub use aidash_domain::notice::Interrupt as EnforcementCause;
use aidash_domain::workload::{Workload, WorkloadIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Leave room above the largest identifier-only JSON while bounding decode work.
pub const MAX_SIGNAL_BYTES: usize = 512;
pub const WORK_QUEUE_GROUP: &str = "workers";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticePriority {
	Normal,
	High,
	Urgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunNewsSignal {
	pub workspace_id: Uuid,
	pub task_id: Uuid,
	pub run_id: Uuid,
	pub notice_id: Uuid,
	pub goal_revision: GoalRevision,
	pub priority: NoticePriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkReadySignal {
	pub tenant_id: Uuid,
	pub workspace_id: Uuid,
	pub task_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DemandChangedSignal {
	pub workspace_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnforcementSignal {
	pub workspace_id: Uuid,
	pub task_id: Uuid,
	pub run_id: Uuid,
	pub execution_generation: ExecutionGeneration,
	pub cause: EnforcementCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEvent {
	/// Recover outstanding work, Notices and deadlines, including across a reconnect.
	RecheckPostgres,
	RunNews(RunNewsSignal),
	WorkReady(WorkReadySignal),
	DemandChanged(DemandChangedSignal),
	Enforcement(EnforcementSignal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalScope(String);

impl SignalScope {
	/// Match deploy/nats/start.py exactly. Lengths are UTF-8 byte counts.
	pub fn new(deployment_id: &str, namespace: &str, cell: &str) -> Result<Self> {
		WorkloadIdentity::new(Workload::Worker, Some(cell.to_owned()))?;
		if !deployment_id.strip_prefix("aidash://").is_some_and(|node| {
			(1..=100).contains(&node.len())
				&& node.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
		}) {
			return Err(Error::Invalid("invalid NATS Deployment".into()));
		}
		let digest = Sha256::digest(format!(
			"{}:{namespace}:{}:{deployment_id}:v1",
			namespace.len(),
			deployment_id.len()
		));
		Ok(Self(format!("aidash.wake.v1.{digest:x}.{cell}")))
	}

	pub fn run_news(&self, run_id: Uuid) -> String {
		format!("{}.run.{run_id}", self.0)
	}

	pub fn work_ready(&self) -> String {
		format!("{}.work", self.0)
	}

	pub fn demand_changed(&self) -> String {
		format!("{}.demand", self.0)
	}

	pub fn enforcement(&self) -> String {
		format!("{}.enforce", self.0)
	}

	pub(super) fn encode(&self, event: WakeEvent) -> Option<(String, bytes::Bytes)> {
		let (subject, data) = match event {
			WakeEvent::RunNews(s) => (self.run_news(s.run_id), serde_json::to_vec(&s)),
			WakeEvent::WorkReady(s) => (self.work_ready(), serde_json::to_vec(&s)),
			WakeEvent::DemandChanged(s) => (self.demand_changed(), serde_json::to_vec(&s)),
			WakeEvent::Enforcement(s) => (self.enforcement(), serde_json::to_vec(&s)),
			WakeEvent::RecheckPostgres => return None,
		};
		let data = data.ok()?;
		(data.len() <= MAX_SIGNAL_BYTES).then(|| (subject, data.into()))
	}

	pub(super) fn decode(&self, subject: &str, payload: &[u8]) -> Option<WakeEvent> {
		// Serde also accepts a positional JSON array for a struct. Only the
		// named object representation is part of this protocol.
		if payload.len() > MAX_SIGNAL_BYTES || !payload.trim_ascii_start().starts_with(b"{") {
			return None;
		}
		match subject.strip_prefix(&self.0)? {
			".work" => serde_json::from_slice(payload)
				.ok()
				.map(WakeEvent::WorkReady),
			".demand" => serde_json::from_slice(payload)
				.ok()
				.map(WakeEvent::DemandChanged),
			".enforce" => serde_json::from_slice(payload)
				.ok()
				.map(WakeEvent::Enforcement),
			suffix => {
				let run = suffix.strip_prefix(".run.")?;
				let news: RunNewsSignal = serde_json::from_slice(payload).ok()?;
				(run == news.run_id.to_string()).then_some(WakeEvent::RunNews(news))
			}
		}
	}
}
