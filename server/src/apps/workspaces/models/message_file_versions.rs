//! Persistent citations from a message to exact File versions.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "workspaces", table_name = "message_file_versions")]
#[derive(Serialize, Deserialize)]
pub struct MessageFileVersion {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "message_file_versions_message_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub message: ForeignKeyField<crate::apps::workspaces::models::Message>,
	#[field]
	pub file_id: uuid::Uuid,
	#[field(null = true)]
	pub remote_run_id: Option<uuid::Uuid>,
	#[field(null = true)]
	pub remote_expires_at: Option<DateTime<Utc>>,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub area_id: uuid::Uuid,
	#[field]
	pub revision: i64,
	#[field(field_type = "text")]
	pub path: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub size: i64,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field(auto_now_add = true)]
	pub created_at: DateTime<Utc>,
}
