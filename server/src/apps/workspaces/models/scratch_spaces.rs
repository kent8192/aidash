//! Tenant-owned Scratch Space records.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "scratch_spaces")]
#[derive(Serialize, Deserialize)]
pub struct ScratchSpace {
	#[field(default = false)]
	pub is_default: bool,
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub creator: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field]
	pub revision: i64,
	#[field]
	pub wipe_generation: i64,
	#[field(default = 0)]
	pub wipe_completed_generation: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub last_used_at: DateTime<Utc>,
}

#[model(app_label = "workspaces", table_name = "scratch_space_settings")]
#[derive(Serialize, Deserialize)]
pub struct ScratchSpaceSettings {
	#[field(primary_key = true)]
	pub space_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub settings: Json<Value>,
}

#[model(app_label = "workspaces", table_name = "scratch_space_members")]
#[derive(Serialize, Deserialize)]
pub struct ScratchSpaceMember {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "scratch_space_members_space_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub space: ForeignKeyField<ScratchSpace>,
	#[field(field_type = "text")]
	pub subject: String,
}
