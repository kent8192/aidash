//! Independent subscriptions from conducted Root Tasks to Duty observations.
use chrono::{DateTime, Utc};
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "duty_plan_waits")]
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DutyPlanWait {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub thread_id: Uuid,
	#[field]
	pub root_task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub duty_id: Uuid,
	#[field]
	pub trigger_id: Uuid,
	#[field(field_type = "text")]
	pub requester: String,
	#[field]
	pub matches: Json<serde_json::Value>,
	#[field(field_type = "text")]
	pub condition: String,
	#[field(null = true)]
	pub event_id: Option<Uuid>,
	#[field(null = true)]
	pub released_at: Option<DateTime<Utc>>,
	#[field]
	pub observation_only: bool,
	/// The last event of the Duty when a document wrote this wait; only a later one
	/// answers it. None when any event does (`task_plan_observe`).
	#[field(null = true)]
	pub after_seq: Option<i64>,
	/// When Aidash looked for events that were delivered while the document that wrote
	/// this wait was being applied. Only a wait with `after_seq` needs it.
	#[field(null = true)]
	pub caught_up_at: Option<DateTime<Utc>>,
}
