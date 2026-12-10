//! The event stream of one Subnode (ADR 0197). The storage key scopes every
//! sequence to that Subnode. A Card supplies the trace across all its streams.
use super::{QueueItemSpec, Topology, team::Work, work_queue::*};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
	pub sequence: u64,
	pub cause: Option<u64>,
	pub dedup_key: String,
	pub trace_id: Uuid,
	pub at: DateTime<Utc>,
	pub change: Change,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppliedTopology {
	/// Agent, External Agent and explicit model references are exact id@version.
	pub document: Topology,
	pub conductor: Uuid,
	pub links: BTreeMap<String, Uuid>,
	pub limits: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
	pub task: Uuid,
	pub run: Option<Uuid>,
	pub returned: bool,
	pub pending: Vec<(Uuid, String)>,
	pub receives_node_inputs: bool,
	pub stopped: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
	HandedOff {
		text: String,
	},
	Asked {
		from: String,
		thread: String,
		to: String,
		text: String,
	},
	Passed {
		from: String,
		text: String,
	},
	Answered {
		from: String,
		node_task: Option<Uuid>,
		text: String,
	},
	Note {
		from: String,
		thread: String,
		named: Vec<String>,
		text: String,
	},
	NodeBound {
		participant: String,
		task: Uuid,
	},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Completed {
		summary: Option<String>,
		acp: Option<AcpItemMetadata>,
	},
	Conflict(String),
	Failed(String),
	Retry(String),
	SignIn {
		profile: AcpProfileKey,
		request_id: String,
	},
	Outage {
		profile: AcpProfileKey,
		reset_at: Option<String>,
		reason: String,
	},
	Reconcile(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
	Item { queue: String, item: String },
	Participant(String),
	Subnode,
	Parent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
	TopologyApplied(Box<AppliedTopology>),
	ParticipantJoined {
		participant: String,
		task: Uuid,
	},
	ParticipantLeft {
		participant: String,
	},
	RunBound {
		participant: String,
		run: Uuid,
	},
	Woken {
		participant: String,
		pending: Option<(Uuid, String)>,
		receives_node_inputs: bool,
	},
	Routed(Route),
	Enqueued {
		queue: String,
		waiter: Option<String>,
		wave: Option<String>,
		items: Vec<QueueItemSpec>,
	},
	/// The batch selected by the queue policy, paired with fresh child Tasks.
	Taken {
		queue: String,
		tasks: BTreeMap<String, Uuid>,
		budget_refused: bool,
	},
	Settled {
		queue: String,
		item: String,
		task: Uuid,
		outcome: Outcome,
	},
	LimitChanged {
		queue: String,
		limit: Option<u32>,
	},
	Evaluated {
		queue: String,
		signals: ScalingSignals,
		capacity_waiting: bool,
	},
	HoldReleased {
		queue: String,
		sign_in: bool,
	},
	Stopped {
		scope: Stop,
		reason: String,
	},
	NodeStopRequested {
		task: Uuid,
	},
	NodeStopConfirmed {
		task: Uuid,
	},
	Refused(Refusal),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
	Stopped,
	StaleHolder,
	Unlinked,
	UnknownParticipant,
	UnknownQueue,
	UnknownItem,
	DuplicateTask,
	Ended,
	UnresolvedVersion,
	Invalid(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Queue {
	pub state: WorkQueueState,
	pub waiter: Option<String>,
	pub capacity_waiting: bool,
	pub last_evaluated_at: Option<DateTime<Utc>>,
	pub settled_trees: Vec<(Uuid, DateTime<Utc>)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
	pub sequence: u64,
	pub topology: Option<Box<AppliedTopology>>,
	pub members: BTreeMap<String, Member>,
	pub queues: BTreeMap<String, Queue>,
	pub work: Work,
	pub stopped: Option<String>,
	pub pending_node_stops: BTreeSet<Uuid>,
	pub node_tasks: BTreeMap<Uuid, String>,
	pub used_tasks: BTreeSet<Uuid>,
	pub started_at: Option<DateTime<Utc>>,
	pub last_change_at: Option<DateTime<Utc>>,
	pub seen: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CostAttribution {
	pub requester: String,
	pub card: Uuid,
	pub participant: String,
	pub model: crate::registry::EntityRef,
}
