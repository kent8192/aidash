//! Persistent tasks records.

use crate::apps::workspaces::services::states::TaskStatus;
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "tasks")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,

	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "tasks_thread_id_fkey",
		db_index = false
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub description: String,
	#[field(field_type = "text", null = true)]
	pub goal: Option<String>,
	#[field(field_type = "text", null = true)]
	pub outcome: Option<String>,
	#[field(field_type = "text", null = true)]
	pub outcome_reason: Option<String>,
	#[field(null = true)]
	pub node_handoff: Option<Json<Value>>,
	#[field(null = true)]
	pub node_handoff_card_id: Option<Uuid>,
	#[field(null = true)]
	pub goal_history: Option<Json<Value>>,
	#[field(null = true)]
	pub goal_verdicts: Option<Json<Value>>,
	#[field(field_type = "text", max_length = 64)]
	pub status: TaskStatus,
	#[field]
	pub requirements: Json<Value>,
	#[field(null = true)]
	pub journal_range: Option<Json<Value>>,
	#[field(field_type = "text", null = true)]
	pub owner: Option<String>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub dependencies: Vec<Uuid>,

	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "tasks_parent_id_fkey",
		db_index = false,
		null = true
	)]
	pub parent: ForeignKeyField<crate::apps::workspaces::models::Task>,
	#[field(null = true)]
	pub started_by_duty: Option<Uuid>,
	#[field(null = true)]
	pub task_model: Option<Json<aidash_domain::TaskModel>>,
	#[field(default = 0)]
	pub revision: i64,
	#[field(field_type = "text", null = true)]
	pub creation_key: Option<String>,
	#[field(field_type = "text", null = true)]
	pub completion_key: Option<String>,
	#[field(null = true)]
	pub abandoned_by_run_id: Option<Uuid>,
	#[field(null = true)]
	pub abandoned_by_attempt_id: Option<Uuid>,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	/// Set by the database. Older Tasks keep NULL until their first change after the upgrade.
	#[field(null = true)]
	pub updated_at: Option<DateTime<Utc>>,
}
