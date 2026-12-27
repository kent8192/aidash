//! Persistent threads records.

use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "workspaces", table_name = "threads")]
#[derive(Serialize, Deserialize)]
pub struct Thread {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Node of the Tenant that the Thread belongs to.
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "threads_scratch_space_fkey",
		db_index = false,
		on_update = Restrict
	)]
	pub scratch_space: ForeignKeyField<crate::apps::workspaces::models::ScratchSpace>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field(field_type = "text")]
	pub title: String,
	#[field(default = 0)]
	pub revision: i64,
	/// When its owner or a Node administrator deleted it; every read and
	/// write of a deleted Thread refuses (#1008).
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(default = false)]
	pub scratch_wipe_requested: bool,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
	#[field(default = false)]
	pub conducted: bool,
	#[field(default = false)]
	pub node_readable: bool,
	#[field(null = true)]
	pub card_number: Option<i64>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "threads_card_fkey",
		db_index = false,
		on_delete = Cascade,
		null = true
	)]
	pub card_thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field(null = true)]
	pub closed_at: Option<DateTime<Utc>>,
	/// When its Root Task entered failed. Cleared when the Root leaves failed,
	/// so reopening and failing again starts a fresh idle-failure window
	/// (#1271 decision 4).
	#[field(null = true)]
	pub root_failed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub archived_at: Option<DateTime<Utc>>,
	#[field(null = true, unique = true)]
	pub incoming_admission: Option<uuid::Uuid>,
	#[field(null = true)]
	pub topology: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub task_plan: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub playbooks: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub reference_snapshots: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub completion_review: Option<bool>,
}
