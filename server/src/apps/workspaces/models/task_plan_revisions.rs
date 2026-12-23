//! Immutable snapshots of the structure committed to a Root Task plan.
use reinhardt::{db::associations::ForeignKeyField, db::orm::Json, model};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "task_plan_revisions")]
#[derive(Serialize, Deserialize)]
pub(crate) struct TaskPlanRevision {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "task_plan_revisions_thread_id_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub thread: ForeignKeyField<super::Thread>,
	#[field]
	pub snapshot: Json<serde_json::Value>,
}
