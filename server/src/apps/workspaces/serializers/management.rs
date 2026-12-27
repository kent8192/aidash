//! Management API contracts.
use crate::registry::EntityRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Opening a Thread (#1008, ADR 0140). With a `target`, the `request` is
/// a person's request to that Agent or Node: it becomes the first message
/// and the description of the Root Task, delegated when the target is an Agent. Without a
/// target a request starts the Conductor. A title alone opens an empty Thread.
#[derive(Deserialize, Serialize, JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThreadInput {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_model: Option<aidash_domain::TaskModel>,
	#[serde(
		default,
		deserialize_with = "crate::apps::workspaces::services::validation::trimmed_text"
	)]
	pub(crate) title: String,
	#[serde(
		default,
		deserialize_with = "crate::apps::workspaces::services::validation::optional_trimmed_text"
	)]
	pub(crate) request: Option<String>,
	/// Write commands that must run as inline code spans in backticks.
	pub(crate) goal: Option<String>,
	#[serde(default)]
	pub(crate) target: Option<EntityRef>,
	/// Approved Playbooks the Thread uses, adapted or as written (contract
	/// section 3). At most three; as written takes exactly one.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[schemars(length(max = 3))]
	pub(crate) playbooks: Vec<EntityRef>,
	/// `adapted` by default; `as_written` keeps the Playbook's structure.
	#[serde(default)]
	pub(crate) playbook_use: aidash_domain::threads::playbooks::PlaybookUse,
	/// The person's own Duty for each standing Duty a Playbook leaves open, by
	/// Playbook id and then `task/duty` (#1659).
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub(crate) standing_duties: aidash_domain::threads::playbooks::StandingDuties,
	#[serde(default)]
	pub(crate) target_kind: Option<aidash_domain::threads::ThreadTargetKind>,
	/// The Node the Thread belongs to. The Tenant's default Node when absent.
	#[serde(default)]
	pub(crate) node: Option<aidash_domain::nodes::NodeName>,
	#[serde(default)]
	pub(crate) scratch_space_id: Option<Uuid>,
	/// Start in share-intended mode without Personal L0 injection (ADR 0241).
	#[serde(default)]
	pub(crate) share_intended: bool,
	/// Optional override for Completion Review on this Thread (ADR 0271).
	/// Absent inherits the Scratch Space setting.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) completion_review: Option<bool>,
}
/// Updating a Thread's title and optional Completion Review override.
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TitleInput {
	pub(crate) revision: i64,
	pub(crate) title: String,
	/// Omit to keep the current override or send null to inherit the Space default.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "aidash_domain::scratch::deserialize_completion_review_override"
	)]
	#[schemars(with = "Option<bool>")]
	pub(crate) completion_review: Option<Option<bool>>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MessageInput {
	#[serde(default)]
	pub(crate) attachment_ids: Vec<Uuid>,
	pub(crate) content: String,
	pub(crate) idempotency_key: Option<Uuid>,
}
#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct AbandonInput {
	pub(crate) revision: i64,
	pub(crate) reason: String,
}

/// Continue the event history in a Thread snapshot.
#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
pub struct ThreadSnapshotQuery {
	pub events_before: Option<i64>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadVisibility {
	pub node_readable: bool,
}

/// A person's queue limit edit (ADR 0193). A missing `max_concurrency`
/// clears the limit; `expected_revision` is the limit revision the person
/// read (0 when none was set).
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueLimitInput {
	pub expected_revision: i64,
	#[serde(default)]
	pub max_concurrency: Option<u32>,
	#[serde(default)]
	pub why_limit: Option<String>,
}

/// The exit a person takes from a Work Queue's Pilot Gate (ADR 0253).
/// `epoch` is the gate state they decided about. Closing the queue is its own
/// operation.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PilotDecisionInput {
	pub(crate) epoch: u64,
	/// `retry` starts a new round with a fresh sample. `waive` lets the queue
	/// go on under its present configuration.
	pub(crate) decision: String,
	pub(crate) reason: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveTopology {
	pub revision: i64,
	pub name: String,
	pub description: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SendHoldLifted {
	pub(crate) lifted: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct DraftPending {
	pub pending: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct TaskCreateError {
	pub error: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct DraftConflict {
	pub error: String,
}

/// What a person wants corrected in the result of a closed Thread. The closed
/// Thread stays closed; a new conducted Thread does the work.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CorrectionInput {
	/// What is wrong and how it should be. The new Thread starts from it.
	pub(crate) reason: String,
	/// The first line of the reason when absent.
	#[serde(default)]
	pub(crate) title: Option<String>,
	#[serde(default)]
	pub(crate) node: Option<aidash_domain::nodes::NodeName>,
	#[serde(default)]
	pub(crate) task_model: Option<aidash_domain::TaskModel>,
	/// The Completion Message the selection was made from.
	#[serde(default)]
	pub(crate) completion_message_id: Option<Uuid>,
	#[serde(default)]
	pub(crate) deliverable_ids: Vec<aidash_domain::settlement::DeliverableId>,
	#[serde(default)]
	pub(crate) drive_versions: Vec<aidash_domain::deliverable::DriveVersionRef>,
}
